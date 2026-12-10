mod builder;
mod config;
mod host;
mod provider;

use std::ffi::OsString;
use std::process::{ExitCode, ExitStatus};

use anyhow::{Context, Result, bail};
use cargo_plane_provider::{BuildEnvironment, Host, Setup};
use serde_json::json;

use config::{Config, Remote};
use host::{SetupHost, Terminal};

const LIFECYCLE: &[&str] = &["takeoff", "land", "status", "purge"];

const USAGE: &str = "\
Docker, but in the cloud(s): run image builds on a remote machine.

Usage: docker plane [--remote <name>] build [docker buildx build args...]
       docker plane [--remote <name>] bake [docker buildx bake args...]
       docker plane takeoff | land | status | purge [<remote>]
       docker plane [--remote <name>] setup <provider> [--help]

Also runs as `docker-plane`, without being installed as a Docker CLI plugin.

Builds go through Docker Buildx, which sends the build context and streams
the output. Arguments are passed on unchanged, except --builder, which
docker-plane sets itself. Pass --load to get the image into your local
Docker engine or --push to publish it; without either, the result only
stays in the remote's build cache.

With provider = \"local\", builds run in your current Docker context.

Setup:
  setup local       configure Buildx in your current Docker context
  setup ssh         configure an existing SSH host that runs Docker
  setup fly         install flyctl, log in and create a Fly.io Docker host
  setup codespace   create a GitHub Codespace (or pick one) to build on

Lifecycle:
  takeoff   start the remote and prepare its Buildx builder
  land      stop the remote; its caches are kept
  status    show the remote's state, without starting it
  purge     permanently delete what `setup` created (asks first)

Options:
  --remote <name>   remote to use (default: DOCKER_PLANE_REMOTE, then the config)
  -h, --help        show this help
  -V, --version     show the version

Config: .docker/plane.toml in the project, ~/.config/docker-plane/config.toml
";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Docker asks every CLI plugin to describe itself.
    if args
        .first()
        .is_some_and(|a| a == "docker-cli-plugin-metadata")
    {
        println!(
            "{}",
            json!({
                "SchemaVersion": "0.1.0",
                "Vendor": "docker-plane",
                "Version": env!("CARGO_PKG_VERSION"),
                "ShortDescription": "Docker builds on remote machines",
            })
        );
        return Ok(ExitCode::SUCCESS);
    }
    let invoked_by_docker = std::env::var_os("DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND").is_some();
    let globals = docker_globals(&mut args, invoked_by_docker)?;

    let mut remote_name = std::env::var("DOCKER_PLANE_REMOTE")
        .ok()
        .filter(|name| !name.is_empty());
    while let Some(arg) = args.first() {
        if arg == "--remote" {
            args.remove(0);
            if args.is_empty() {
                bail!("--remote needs a value");
            }
            remote_name = Some(utf8(args.remove(0), "remote names")?);
        } else if let Some(name) = arg.to_str().and_then(|a| a.strip_prefix("--remote=")) {
            remote_name = Some(name.to_owned());
            args.remove(0);
        } else if arg == "-h" || arg == "--help" {
            print!("{USAGE}");
            return Ok(ExitCode::SUCCESS);
        } else if arg == "-V" || arg == "--version" {
            println!("docker-plane {}", env!("CARGO_PKG_VERSION"));
            return Ok(ExitCode::SUCCESS);
        } else {
            break;
        }
    }
    if args.is_empty() {
        print!("{USAGE}");
        return Ok(ExitCode::FAILURE);
    }
    if let Some(name) = &remote_name {
        config::validate_name(name)?;
    }

    let command = utf8(args.remove(0), "commands")?;
    match command.as_str() {
        "help" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        "setup" => setup_command(&args, remote_name.as_deref(), &globals),
        "build" | "bake" => build(&command, &args, remote_name.as_deref(), &globals),
        name if LIFECYCLE.contains(&name) => lifecycle(name, &args, remote_name, &globals),
        other => bail!("unknown command `{other}`; run `docker plane --help`"),
    }
}

/// `docker plane build` and `bake`: Buildx's commands, on the remote's builder.
fn build(
    command: &str,
    args: &[OsString],
    remote_name: Option<&str>,
    globals: &[OsString],
) -> Result<ExitCode> {
    let options = || args.iter().take_while(|a| *a != "--");
    // Buildx's own help; never starts a machine or needs a configured remote.
    if options().any(|a| a == "--help" || a == "-h") {
        let status = builder::docker()
            .args(globals)
            .args(["buildx", command, "--help"])
            .status()
            .context("running docker")?;
        return Ok(exit_code(status));
    }
    if options()
        .any(|a| a == "--builder" || a.to_str().is_some_and(|a| a.starts_with("--builder=")))
    {
        bail!(
            "docker-plane picks the builder; choose a remote with `--remote <name>` before `{command}`"
        );
    }

    let remote = Config::load()?.select(remote_name)?;
    if remote.provider == "local" {
        let status = builder::docker()
            .args(globals)
            .args(["buildx", command])
            .args(args)
            .status()
            .context("running docker buildx")?;
        return Ok(exit_code(status));
    }
    check_buildx(globals)?;
    let connection = builder::connect(&remote)?;
    Ok(exit_code(connection.build(command, args, globals)?))
}

/// `takeoff`, `land`, `status` and `purge`. They take the remote as an
/// optional argument too: `docker plane purge fly` is
/// `docker plane --remote fly purge`.
fn lifecycle(
    command: &str,
    args: &[OsString],
    mut remote_name: Option<String>,
    globals: &[OsString],
) -> Result<ExitCode> {
    match args {
        [] => {}
        [help] if help == "-h" || help == "--help" => {
            print!("{USAGE}");
            return Ok(ExitCode::SUCCESS);
        }
        [name] => {
            let name = utf8(name.clone(), "remote names")?;
            config::validate_name(&name)?;
            match &remote_name {
                Some(other) if *other != name => {
                    bail!("conflicting remotes: `--remote {other}` and `{name}`")
                }
                _ => remote_name = Some(name),
            }
        }
        [_, extra, ..] => bail!(
            "unexpected argument `{}`; usage: docker plane {command} [remote]",
            extra.to_string_lossy()
        ),
    }

    let config = Config::load()?;
    let remote = config.select(remote_name.as_deref())?;
    let name = &remote.name;
    if remote.provider == "local" && command != "purge" {
        println!("{name}: Buildx in the current Docker context");
        return Ok(ExitCode::SUCCESS);
    }
    match command {
        "takeoff" => {
            check_buildx(globals)?;
            let connection = builder::connect(&remote)?;
            connection.ensure_builder(globals)?;
            Terminal.status(
                "Connected",
                &format!("to {name} (Buildx builder {})", connection.builder),
            );
        }
        "land" => {
            provider::lookup(&remote.provider)?.down(&remote.config, &Terminal)?;
            Terminal.status("Landed", name);
        }
        "status" => println!(
            "{name}: {}",
            provider::lookup(&remote.provider)?.status(&remote.config, &Terminal)?
        ),
        "purge" => {
            if purge(&remote)? {
                config.remove(name)?;
                if remote.provider != "local" {
                    builder::forget_builder(&remote, globals);
                }
                Terminal.status("Purged", name);
            } else {
                Terminal.status("Kept", &format!("{name} (not confirmed)"));
            }
        }
        _ => unreachable!(),
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether the remote's resources are gone and it can be forgotten.
fn purge(remote: &Remote) -> Result<bool> {
    // These providers create nothing. An SSH host's Docker data isn't ours to
    // delete: only forget the remote and its builder registration.
    let nothing_created = match remote.provider.as_str() {
        "local" => Some("Nothing else is deleted"),
        "ssh" => Some("The host and its Docker data are left alone"),
        _ => None,
    };
    if let Some(note) = nothing_created {
        if !Terminal.interactive() {
            bail!("`docker plane purge` asks for confirmation; run it in a terminal");
        }
        return Terminal.confirm(
            &format!(
                "Remove remote `{}` from the configuration? {note}",
                remote.name
            ),
            false,
        );
    }
    provider::lookup(&remote.provider)?.purge(&remote.config, &Terminal)
}

fn setup_usage() -> String {
    let mut usage = String::from(
        "Usage: docker plane [--remote <name>] setup <provider> [options]\n\n\
         Configures a provider in the project's .docker/plane.toml.\n\
         `docker plane setup <provider> --help` shows a provider's options.\n\n\
         Providers:\n",
    );
    for (name, creates) in provider::setups() {
        usage += &format!("  {name:<12} {creates}\n");
    }
    usage
}

const LOCAL_USAGE: &str = "\
Usage: docker plane [--remote <name>] setup local

Configures a remote (default name: local) that builds with Buildx in your
current Docker context: no machine, no lifecycle. Takes no options.
";

/// `docker plane setup <provider>`: the provider creates what it needs and
/// saves the remote's config; then the Buildx builder is prepared on it.
fn setup_command(
    args: &[OsString],
    remote_name: Option<&str>,
    globals: &[OsString],
) -> Result<ExitCode> {
    let args: Vec<String> = args
        .iter()
        .map(|arg| utf8(arg.clone(), "setup arguments"))
        .collect::<Result<_>>()?;
    let provider_name = match args.first().map(String::as_str) {
        None => {
            print!("{}", setup_usage());
            return Ok(ExitCode::FAILURE);
        }
        Some("-h" | "--help" | "help") => {
            print!("{}", setup_usage());
            return Ok(ExitCode::SUCCESS);
        }
        Some(flag) if flag.starts_with('-') => {
            bail!("unknown option `{flag}` for `setup`\n\n{}", setup_usage())
        }
        Some(name) => name,
    };
    let args = &args[1..];
    let name = remote_name.unwrap_or(provider_name);
    config::validate_name(name)?;

    let config = Config::load()?;
    let configured = config.project_remote(name)?;
    if let Some(table) = &configured {
        let configured = table
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(name);
        if configured != provider_name {
            bail!(
                "remote `{name}` already uses provider `{configured}`; pick another name \
                 with `docker plane --remote <name> setup {provider_name}`"
            );
        }
    }
    // How providers know to prepare a Docker host instead of a Rust one.
    let mut existing = configured.unwrap_or_else(|| json!({}));
    existing[BuildEnvironment::KEY] = "docker".into();

    if provider_name == "local" {
        match args {
            [] => {}
            [help] if help == "-h" || help == "--help" => {
                print!("{LOCAL_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            [other, ..] => {
                bail!("unexpected argument `{other}` for `setup local`\n\n{LOCAL_USAGE}")
            }
        }
        check_buildx(globals)?;
        config.save(name, provider_name, &json!({}))?;
        Terminal.status(
            "Ready",
            &format!("local Buildx; try `docker plane --remote {name} build --load -t my-app .`"),
        );
        return Ok(ExitCode::SUCCESS);
    }

    let provider = provider::lookup(provider_name)?;
    let setup = Setup {
        remote: name.into(),
        project_dir: Some(config.root().to_path_buf()),
        config: Some(existing),
        args: args.to_vec(),
    };
    let host = SetupHost::new(&config, name, provider_name, globals);
    provider.setup(&setup, &host)?;
    // Only a setup that saved a remote needs Buildx: help and Fly's --eject don't.
    host.finish()?;
    Ok(ExitCode::SUCCESS)
}

pub fn check_buildx(globals: &[OsString]) -> Result<()> {
    let output = builder::docker()
        .args(globals)
        .args(["buildx", "version"])
        .output()
        .context("the Docker CLI was not found; install it, with the Buildx plugin")?;
    if !output.status.success() {
        bail!(
            "docker-plane needs the Docker Buildx plugin locally: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn utf8(value: OsString, what: &str) -> Result<String> {
    value
        .into_string()
        .map_err(|_| anyhow::anyhow!("{what} must be valid UTF-8"))
}

fn exit_code(status: ExitStatus) -> ExitCode {
    use std::os::unix::process::ExitStatusExt;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// Docker's global flags that take a value as their next argument.
const GLOBAL_FLAGS_WITH_VALUE: &[&str] = &[
    "--config",
    "--context",
    "-c",
    "--host",
    "-H",
    "--log-level",
    "-l",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

/// Split off Docker's global flags. Docker runs a plugin with its own
/// arguments: the global flags, then `plane`, then ours. They go to every
/// docker we run, so `docker --context x plane build` builds with context x.
/// Run directly (`docker-plane build`), there are none.
fn docker_globals(args: &mut Vec<OsString>, invoked_by_docker: bool) -> Result<Vec<OsString>> {
    if args.first().is_some_and(|a| a == "plane") {
        args.remove(0);
        return Ok(Vec::new());
    }
    if !invoked_by_docker {
        return Ok(Vec::new());
    }
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "plane" {
            let globals = args.drain(..index).collect();
            args.remove(0);
            return Ok(globals);
        }
        let flag = arg
            .to_str()
            .context("Docker's global flags must be valid UTF-8")?;
        if GLOBAL_FLAGS_WITH_VALUE.contains(&flag) {
            index += 2;
        } else if flag.starts_with('-') {
            index += 1;
        } else {
            bail!("expected `plane` after Docker's global flags, found `{flag}`");
        }
    }
    bail!("Docker ran this plugin without the `plane` command")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn standalone_has_no_docker_globals() {
        let mut args = os(&["--remote", "box", "build", "."]);
        assert!(docker_globals(&mut args, false).unwrap().is_empty());
        assert_eq!(args, os(&["--remote", "box", "build", "."]));
    }

    #[test]
    fn plugin_invocation_strips_plane() {
        let mut args = os(&["plane", "build", "."]);
        assert!(docker_globals(&mut args, true).unwrap().is_empty());
        assert_eq!(args, os(&["build", "."]));
    }

    #[test]
    fn plugin_invocation_keeps_docker_globals() {
        let mut args = os(&[
            "--context",
            "remote",
            "--debug",
            "--config=/tmp/d",
            "plane",
            "bake",
            "plane",
        ]);
        let globals = docker_globals(&mut args, true).unwrap();
        assert_eq!(
            globals,
            os(&["--context", "remote", "--debug", "--config=/tmp/d"])
        );
        assert_eq!(args, os(&["bake", "plane"]));
    }

    #[test]
    fn a_global_flag_value_named_plane_is_not_the_command() {
        let mut args = os(&["--context", "plane", "plane", "build"]);
        let globals = docker_globals(&mut args, true).unwrap();
        assert_eq!(globals, os(&["--context", "plane"]));
        assert_eq!(args, os(&["build"]));
    }

    #[test]
    fn plugin_invocation_without_plane_fails() {
        assert!(docker_globals(&mut os(&["--debug"]), true).is_err());
        assert!(docker_globals(&mut os(&["build"]), true).is_err());
    }

    #[test]
    fn usage_lists_every_builtin_setup() {
        let usage = setup_usage();
        for (name, _) in provider::setups() {
            assert!(usage.contains(name), "{name} missing from setup usage");
        }
    }
}
