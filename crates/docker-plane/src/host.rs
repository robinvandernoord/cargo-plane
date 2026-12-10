//! docker-plane's side of `cargo_plane_provider::Host`: what providers may ask
//! of us. `Terminal` for ordinary commands, `SetupHost` for `docker plane setup`.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::process::Stdio;

use anyhow::{Result, bail};
use cargo_plane_provider::{Host, RemoteOutput};
use serde_json::Value;

use crate::builder::{self, Connection};
use crate::config::Config;

/// The terminal, and nothing else.
pub struct Terminal;

impl Host for Terminal {
    fn status(&self, verb: &str, message: &str) {
        eprintln!("{verb:>12} {message}");
    }

    fn warn(&self, message: &str) {
        eprintln!("warning: {message}");
    }

    fn interactive(&self) -> bool {
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }

    fn ask(&self, question: &str, default: Option<&str>) -> Result<String> {
        if !self.interactive() {
            bail!("{question}: run this command in a terminal");
        }
        loop {
            match default {
                Some(default) if !default.is_empty() => eprint!("{question} [{default}]: "),
                _ => eprint!("{question}: "),
            }
            std::io::stderr().flush()?;
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer)? == 0 {
                bail!("aborted");
            }
            if !answer.trim().is_empty() {
                return Ok(answer.trim().into());
            }
            if let Some(default) = default {
                return Ok(default.into());
            }
        }
    }

    fn confirm(&self, question: &str, default: bool) -> Result<bool> {
        let hint = if default { "Y/n" } else { "y/N" };
        loop {
            let answer = self.ask(&format!("{question} [{hint}]"), Some(""))?;
            match answer.to_ascii_lowercase().as_str() {
                "" => return Ok(default),
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => {}
            }
        }
    }

    fn save_config(&self, _: &Value) -> Result<()> {
        bail!("providers can only save their config during `docker plane setup`")
    }

    fn run_remote(&self, _: &str, _: bool) -> Result<RemoteOutput> {
        bail!("providers can only run remote commands during `docker plane setup`")
    }
}

/// The terminal, the project's config and, once configured, the remote.
pub struct SetupHost<'a> {
    config: &'a Config,
    remote: &'a str,
    provider: &'a str,
    globals: &'a [OsString],
    saved: Cell<bool>,
    connection: RefCell<Option<Connection>>,
}

impl<'a> SetupHost<'a> {
    pub fn new(
        config: &'a Config,
        remote: &'a str,
        provider: &'a str,
        globals: &'a [OsString],
    ) -> Self {
        Self {
            config,
            remote,
            provider,
            globals,
            saved: Cell::new(false),
            connection: RefCell::new(None),
        }
    }

    /// If the provider saved a config, prepare the remote's Buildx builder.
    pub fn finish(&self) -> Result<()> {
        if !self.saved.get() {
            return Ok(());
        }
        crate::check_buildx(self.globals)?;
        self.connect()?;
        let connection = self.connection.borrow();
        connection.as_ref().unwrap().ensure_builder(self.globals)?;
        self.status(
            "Ready",
            &format!(
                "remote `{0}`; try `docker plane --remote {0} build --load -t my-app .`",
                self.remote
            ),
        );
        Ok(())
    }

    fn connect(&self) -> Result<()> {
        if self.connection.borrow().is_none() {
            // The provider saved the config after setup started: read it again.
            let remote = Config::load()?.select(Some(self.remote))?;
            let connection = builder::connect(&remote)?;
            *self.connection.borrow_mut() = Some(connection);
        }
        Ok(())
    }
}

impl Host for SetupHost<'_> {
    fn status(&self, verb: &str, message: &str) {
        Terminal.status(verb, message);
    }
    fn warn(&self, message: &str) {
        Terminal.warn(message);
    }
    fn interactive(&self) -> bool {
        Terminal.interactive()
    }
    fn ask(&self, question: &str, default: Option<&str>) -> Result<String> {
        Terminal.ask(question, default)
    }
    fn confirm(&self, question: &str, default: bool) -> Result<bool> {
        Terminal.confirm(question, default)
    }

    fn save_config(&self, config: &Value) -> Result<()> {
        self.config.save(self.remote, self.provider, config)?;
        self.saved.set(true);
        // Connect again with the new settings.
        *self.connection.borrow_mut() = None;
        Ok(())
    }

    fn run_remote(&self, command: &str, capture: bool) -> Result<RemoteOutput> {
        self.connect()?;
        let connection = self.connection.borrow();
        let mut command = connection.as_ref().unwrap().ssh_command(command);
        command.stdin(Stdio::null());
        if capture {
            let output = command.output()?;
            Ok(RemoteOutput {
                success: output.status.success(),
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into(),
                stderr: String::from_utf8_lossy(&output.stderr).into(),
            })
        } else {
            let status = command.status()?;
            Ok(RemoteOutput {
                success: status.success(),
                code: status.code(),
                ..RemoteOutput::default()
            })
        }
    }
}
