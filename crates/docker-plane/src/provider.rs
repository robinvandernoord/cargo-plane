//! The providers docker-plane can use: cargo-plane's provider crates, each
//! compiled in behind a feature of the same name. They start and stop the
//! machine and say how to reach it over SSH; Buildx does the building.

use anyhow::{Result, bail};
use cargo_plane_provider::AnyProvider;

struct Builtin {
    name: &'static str,
    /// What `setup` creates.
    setup: &'static str,
    make: fn() -> Box<dyn AnyProvider>,
}

const BUILTINS: &[Builtin] = &[
    #[cfg(feature = "ssh")]
    Builtin {
        name: "ssh",
        setup: "an existing SSH host that runs Docker",
        make: || Box::new(cargo_plane_provider_ssh::Ssh),
    },
    #[cfg(feature = "fly")]
    Builtin {
        name: "fly",
        setup: "a Fly.io Docker host that stops itself when idle",
        make: || Box::new(cargo_plane_provider_fly::Fly),
    },
    #[cfg(feature = "codespace")]
    Builtin {
        name: "codespace",
        setup: "a GitHub Codespace with Docker, or pick an existing one",
        make: || Box::new(cargo_plane_provider_codespace::Codespace),
    },
];

/// Providers with a setup, and what it creates.
pub fn setups() -> impl Iterator<Item = (&'static str, &'static str)> {
    std::iter::once(("local", "Buildx in your current Docker context"))
        .chain(BUILTINS.iter().map(|b| (b.name, b.setup)))
}

/// The built-in provider called `name`.
pub fn lookup(name: &str) -> Result<Box<dyn AnyProvider>> {
    if let Some(builtin) = BUILTINS.iter().find(|b| b.name == name) {
        return Ok((builtin.make)());
    }
    let names: Vec<_> = setups().map(|(name, _)| name).collect();
    let hint = match name {
        // cargo-plane's container provider runs a Rust toolchain container.
        // For images, Buildx already runs BuildKit in a container on the host.
        "container" => "; for image builds on a Docker host, use `ssh`",
        _ => "; docker-plane doesn't load provider plugins",
    };
    bail!(
        "unknown provider `{name}` (available: {}){hint}",
        names.join(", ")
    )
}
