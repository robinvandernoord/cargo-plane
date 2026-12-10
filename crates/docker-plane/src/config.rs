//! `.docker/plane.toml`, found upward from the current directory, merged over
//! `~/.config/docker-plane/config.toml`. Separate from cargo-plane's config: a
//! remote here is a Docker host, there a Rust one.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cargo_plane_provider::BuildEnvironment;
use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table};

pub const PROJECT_FILE: &str = ".docker/plane.toml";

pub struct Config {
    pub project: PathBuf,
    global: PathBuf,
    data: Value,
}

#[derive(Debug)]
pub struct Remote {
    pub name: String,
    pub provider: String,
    pub config: Value,
}

impl Config {
    pub fn load() -> Result<Self> {
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            Some(base) => PathBuf::from(base),
            None => cargo_plane_provider::home_dir()?.join(".config"),
        };
        Self::load_from(
            &std::env::current_dir()?,
            base.join("docker-plane/config.toml"),
        )
    }

    /// The config for a command run in `cwd`, with `global` as the user's file.
    fn load_from(cwd: &Path, global: PathBuf) -> Result<Self> {
        let project = cwd
            .ancestors()
            .map(|dir| dir.join(PROJECT_FILE))
            .find(|path| path.is_file())
            .unwrap_or_else(|| cwd.join(PROJECT_FILE));
        let mut data = serde_json::json!({});
        for path in [&global, &project] {
            if path.exists() {
                let text = fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let table: toml::Table =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                merge(&mut data, serde_json::to_value(table)?);
            }
        }
        if data
            .get("remotes")
            .is_some_and(|remotes| !remotes.is_object())
        {
            bail!("remotes must be a table in docker-plane configuration");
        }
        Ok(Self {
            project,
            global,
            data,
        })
    }

    /// The project directory: the one holding `.docker/plane.toml`, or the
    /// current directory if there's no config yet.
    pub fn root(&self) -> &Path {
        self.project.parent().unwrap().parent().unwrap()
    }

    /// The remote's table, from the project's config merged over the global one.
    fn existing(&self, name: &str) -> Option<Value> {
        self.data.get("remotes")?.get(name).cloned()
    }

    /// The remote's table in the project's own config, which is what setup
    /// works on: a global remote of the same name may be another machine.
    pub fn project_remote(&self, name: &str) -> Result<Option<Value>> {
        let doc = read_document(&self.project)?;
        let Some(item) = doc.get("remotes").and_then(|remotes| remotes.get(name)) else {
            return Ok(None);
        };
        if !item.is_table_like() {
            bail!(
                "remotes.{name} must be a table in {}",
                self.project.display()
            );
        }
        let text = fs::read_to_string(&self.project)
            .with_context(|| format!("reading {}", self.project.display()))?;
        let table: toml::Table =
            toml::from_str(&text).with_context(|| format!("parsing {}", self.project.display()))?;
        Ok(serde_json::to_value(table)?
            .get("remotes")
            .and_then(|remotes| remotes.get(name))
            .cloned())
    }

    pub fn select(&self, explicit: Option<&str>) -> Result<Remote> {
        let remotes = self.data.get("remotes").and_then(Value::as_object);
        let configured = self.data.get("remote");
        if configured.is_some_and(|value| !value.is_string()) {
            bail!("remote must be a string in docker-plane configuration");
        }
        let name = explicit.or_else(|| configured.and_then(Value::as_str));
        let name = match name {
            Some(name) => name.to_owned(),
            None => match remotes {
                Some(remotes) if remotes.len() == 1 => remotes.keys().next().unwrap().clone(),
                Some(remotes) if !remotes.is_empty() => bail!(
                    "several remotes are configured; select one with --remote <name>, \
                     DOCKER_PLANE_REMOTE or remote = \"<name>\""
                ),
                _ => bail!(
                    "no remotes configured; run `docker plane setup <provider>` \
                     (see `docker plane setup --help`)"
                ),
            },
        };
        validate_name(&name)?;
        let mut config = self.existing(&name).with_context(|| {
            format!(
                "remote `{name}` is not configured in {PROJECT_FILE} or {}",
                self.global.display()
            )
        })?;
        if !config.is_object() {
            bail!("remotes.{name} must be a table");
        }
        let provider = match config.get("provider") {
            None => name.clone(),
            Some(Value::String(provider)) => provider.clone(),
            Some(_) => bail!("remotes.{name}.provider must be a string"),
        };
        config[BuildEnvironment::KEY] = "docker".into();
        Ok(Remote {
            name,
            provider,
            config,
        })
    }

    /// Merge `update` into the remote's table in the project's config,
    /// preserving comments and unrelated settings. Returns whether this
    /// created the file.
    pub fn save(&self, name: &str, provider: &str, update: &Value) -> Result<bool> {
        validate_name(name)?;
        if !update.is_object() {
            bail!("a remote's settings must be a table");
        }
        let created = !self.project.exists();
        let mut value = update.clone();
        value["provider"] = provider.into();
        value[BuildEnvironment::KEY] = "docker".into();
        let body = toml::to_string(&value)?;
        let body: DocumentMut = body.parse()?;
        let mut doc = read_document(&self.project)?;
        if doc.get("remotes").is_none() {
            let mut remotes = Table::new();
            remotes.set_implicit(true);
            doc["remotes"] = Item::Table(remotes);
        }
        let remotes = doc["remotes"]
            .as_table_like_mut()
            .context("remotes must be a table")?;
        if let Some(Item::Table(existing)) = remotes.get_mut(name) {
            merge_table(existing, body.as_table());
        } else {
            remotes.insert(name, Item::Table(body.as_table().clone()));
        }
        write_document(&self.project, &doc)?;
        if created {
            self.ignore_in_git()?;
        }
        Ok(created)
    }

    /// Add the project's plane.toml to the `.gitignore` next to it: what
    /// `setup` creates belongs to whoever ran it. Only done when the file is
    /// created, so removing the entry to share a remote sticks.
    fn ignore_in_git(&self) -> Result<()> {
        let ignore = self.project.parent().unwrap().join(".gitignore");
        let mut text = match fs::read_to_string(&ignore) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", ignore.display())),
        };
        if text
            .lines()
            .any(|line| line.trim().trim_start_matches('/') == "plane.toml")
        {
            return Ok(());
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("plane.toml\n");
        fs::write(&ignore, text).with_context(|| format!("writing {}", ignore.display()))?;
        eprintln!(
            "{:>12} plane.toml in {} (remove it there to share the remote with your team)",
            "Ignored",
            ignore.display()
        );
        Ok(())
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        // Remove the nearest definition; a global remote with the same name can
        // describe a different machine and must remain untouched.
        for path in [&self.project, &self.global] {
            let mut doc = read_document(path)?;
            let removed = doc
                .get_mut("remotes")
                .and_then(Item::as_table_like_mut)
                .and_then(|remotes| remotes.remove(name))
                .is_some();
            if removed {
                if doc.get("remote").and_then(Item::as_str) == Some(name) {
                    doc.remove("remote");
                }
                write_document(path, &doc)?;
                if path == &self.project {
                    let global = read_document(&self.global)?;
                    if global.get("remotes").and_then(|r| r.get(name)).is_some() {
                        eprintln!(
                            "warning: global remote `{name}` remains in {}; check it before reusing that name",
                            self.global.display()
                        );
                    }
                }
                break;
            }
        }
        Ok(())
    }
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    {
        bail!("remote names must contain only letters, digits, underscores and hyphens");
    }
    Ok(())
}

fn read_document(path: &Path) -> Result<DocumentMut> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .parse()
            .with_context(|| format!("parsing {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_document(path: &Path, doc: &DocumentMut) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, value) => *base = value,
    }
}

fn merge_table(base: &mut Table, over: &Table) {
    for (key, value) in over {
        match (base.get_mut(key), value) {
            (Some(Item::Table(base)), Item::Table(over)) => merge_table(base, over),
            (Some(Item::Value(base)), Item::Value(over)) => {
                let decor = base.decor().clone();
                *base = over.clone();
                *base.decor_mut() = decor;
            }
            _ => {
                base.insert(key, value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project directory and a global config path, both in a temp dir.
    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir_all(project.join("sub")).unwrap();
        let global = temp.path().join("global/config.toml");
        (temp, project, global)
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn project_config_is_found_upward_and_overrides_global() {
        let (_temp, project, global) = dirs();
        write(
            &global,
            "remote = \"box\"\n[remotes.box]\nprovider = \"ssh\"\nhost = \"global\"\nuser = \"me\"\n",
        );
        write(
            &project.join(PROJECT_FILE),
            "[remotes.box]\nhost = \"project\"\n",
        );
        let config = Config::load_from(&project.join("sub"), global).unwrap();
        assert_eq!(config.root(), project);
        let remote = config.select(None).unwrap();
        assert_eq!(remote.name, "box");
        assert_eq!(remote.provider, "ssh");
        assert_eq!(remote.config["host"], "project");
        assert_eq!(remote.config["user"], "me");
        assert_eq!(remote.config[BuildEnvironment::KEY], "docker");
    }

    #[test]
    fn selection_order() {
        let (_temp, project, global) = dirs();
        let file = project.join(PROJECT_FILE);
        let load = || Config::load_from(&project, global.clone()).unwrap();

        let none = load().select(None).unwrap_err().to_string();
        assert!(none.contains("no remotes configured"), "{none}");

        // The provider defaults to the remote's name.
        write(&file, "[remotes.fly]\napp = \"a\"\n");
        let only = load().select(None).unwrap();
        assert_eq!((only.name.as_str(), only.provider.as_str()), ("fly", "fly"));

        write(
            &file,
            "[remotes.fly]\napp = \"a\"\n[remotes.ssh]\nhost = \"h\"\n",
        );
        assert!(load().select(None).is_err());
        assert_eq!(load().select(Some("ssh")).unwrap().name, "ssh");
        assert!(load().select(Some("missing")).is_err());

        write(
            &file,
            "remote = \"ssh\"\n[remotes.fly]\napp = \"a\"\n[remotes.ssh]\nhost = \"h\"\n",
        );
        assert_eq!(load().select(None).unwrap().name, "ssh");
        assert_eq!(load().select(Some("fly")).unwrap().name, "fly");
    }

    #[test]
    fn save_keeps_comments_and_ignores_the_file_in_git() {
        let (_temp, project, global) = dirs();
        let file = project.join(PROJECT_FILE);
        write(
            &file,
            "# mine\nremote = \"box\"\n\n[remotes.box]\nprovider = \"ssh\"\nhost = \"old\" # the box\n",
        );
        let config = Config::load_from(&project, global.clone()).unwrap();
        config
            .save(
                "box",
                "ssh",
                &serde_json::json!({ "host": "new", "port": 2222 }),
            )
            .unwrap();
        config
            .save(
                "fly",
                "fly",
                &serde_json::json!({ "app": "docker-plane-x" }),
            )
            .unwrap();

        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("# mine"), "{text}");
        assert!(text.contains("host = \"new\" # the box"), "{text}");
        let config = Config::load_from(&project, global).unwrap();
        let remote = config.select(None).unwrap();
        assert_eq!(remote.config["port"], 2222);
        assert_eq!(remote.config[BuildEnvironment::KEY], "docker");
        assert_eq!(
            config.select(Some("fly")).unwrap().config["app"],
            "docker-plane-x"
        );

        // The file existed already, so whether git ignores it is left alone.
        assert!(!project.join(".docker/.gitignore").exists());
    }

    #[test]
    fn creating_the_config_ignores_it_in_git_once() {
        let (_temp, project, global) = dirs();
        let config = Config::load_from(&project, global).unwrap();
        let ignore = project.join(".docker/.gitignore");
        write(&ignore, "other");

        assert!(
            config
                .save("box", "ssh", &serde_json::json!({ "host": "h" }))
                .unwrap()
        );
        assert_eq!(fs::read_to_string(&ignore).unwrap(), "other\nplane.toml\n");

        // Removing the entry to share the remote survives the next setup.
        write(&ignore, "other\n");
        assert!(
            !config
                .save("box", "ssh", &serde_json::json!({ "port": 22 }))
                .unwrap()
        );
        assert_eq!(fs::read_to_string(&ignore).unwrap(), "other\n");
    }

    #[test]
    fn setup_works_on_the_project_table_only() {
        let (_temp, project, global) = dirs();
        write(
            &global,
            "[remotes.fly]\napp = \"someone-elses\"\nssh_options = [\"-i\", \"k\"]\n",
        );
        let config = Config::load_from(&project, global.clone()).unwrap();
        assert_eq!(config.project_remote("fly").unwrap(), None);

        config
            .save("fly", "fly", &serde_json::json!({ "app": "mine" }))
            .unwrap();
        let text = fs::read_to_string(project.join(PROJECT_FILE)).unwrap();
        assert!(!text.contains("ssh_options"), "{text}");
        let config = Config::load_from(&project, global).unwrap();
        assert_eq!(
            config.project_remote("fly").unwrap().unwrap()["app"],
            "mine"
        );
        // Selecting still merges: the global settings fill in what's missing.
        assert_eq!(config.select(None).unwrap().config["ssh_options"][1], "k");
    }

    #[test]
    fn remove_prefers_the_project_definition() {
        let (_temp, project, global) = dirs();
        let file = project.join(PROJECT_FILE);
        write(
            &global,
            "[remotes.box]\nprovider = \"ssh\"\nhost = \"global\"\n",
        );
        write(
            &file,
            "remote = \"box\"\n[remotes.box]\nprovider = \"ssh\"\nhost = \"project\"\n",
        );
        let load = || Config::load_from(&project, global.clone()).unwrap();

        load().remove("box").unwrap();
        assert!(!fs::read_to_string(&file).unwrap().contains("box"));
        assert_eq!(load().select(Some("box")).unwrap().config["host"], "global");

        load().remove("box").unwrap();
        assert!(load().select(Some("box")).is_err());
    }

    #[test]
    fn remote_names_are_restricted() {
        assert!(validate_name("my-box_2").is_ok());
        for bad in ["", "a b", "a.b", "a/b", "-x; rm"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }
}
