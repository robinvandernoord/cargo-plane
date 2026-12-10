# docker-plane

Docker, but in the cloud(s).

`docker plane build` runs a Docker Buildx build on a remote machine, so a weak
laptop or a slow uplink doesn't have to do the building. It uses the same
providers as [cargo-plane](https://github.com/robinvandernoord/cargo-plane) for
the machine's lifecycle: a plain SSH host, a Fly.io Machine that starts on
demand and stops itself when idle, or a GitHub Codespace. Buildx does the
rest: it sends the build context, streams the output and exports the result.

```sh
docker plane setup ssh my-build-box
docker plane build --load -t my-app .          # image ends up in your local Docker
docker plane build --push -t ghcr.io/me/my-app .
docker plane bake
```

## Install

```sh
cargo install docker-plane
```

or, from a checkout of this repository, `cargo install --path crates/docker-plane`.
Release archives for Linux and macOS (x86_64 and ARM64) are attached to the
GitHub releases next to cargo-plane's, so
[cargo-binstall](https://github.com/cargo-bins/cargo-binstall) works too:
`cargo binstall docker-plane`.

The binary works on its own as `docker-plane`. To use it as `docker plane`,
register it as a Docker CLI plugin:

```sh
mkdir -p ~/.docker/cli-plugins
ln -s "$(command -v docker-plane)" ~/.docker/cli-plugins/docker-plane
docker plane --help
```

With a custom `DOCKER_CONFIG`, use its `cli-plugins` directory instead. (This
is a CLI plugin; `docker plugin install` manages a different kind of plugin.)

Locally you need the Docker CLI with the Buildx plugin and `ssh`, on Linux or
macOS. A local Docker engine is only needed for `--load`. The remote needs a
Docker daemon that its SSH user can use; no Rust, no rsync.

The providers are compiled in behind the features `ssh`, `fly` and `codespace`
(all on by default), the same crates cargo-plane uses. Unlike cargo-plane,
docker-plane doesn't load provider plugins from PATH.

## Build

```sh
docker plane build --load -t my-app .
docker plane build --push -t ghcr.io/me/my-app .
docker plane build --platform linux/amd64,linux/arm64 --push -t ghcr.io/me/my-app .
docker plane bake -f docker-bake.hcl
docker plane --remote box build --load -t my-app .
```

`build` and `bake` take the arguments of `docker buildx build` and
`docker buildx bake` and pass them on unchanged: cache, secret, SSH agent,
output and progress options all work. The one exception is `--builder`:
docker-plane sets it, and you pick the machine with `--remote` before the
command.

Where the image goes is up to you, as with Buildx itself: `--load` imports it
into the Docker engine of your current context, `--push` publishes it, and
without an output option the result only stays in the remote's build cache.
Multi-platform builds need a builder that supports the platforms (natively or
through emulation set up on the remote).

Docker's global flags before `plane`, as in `docker --context x plane build .`,
go to every docker command docker-plane runs. `--help` on `build` or `bake`
shows Buildx's help and never starts a machine.

## Configure

Run setup inside your project:

```sh
docker plane setup local         # Buildx in your current Docker context
docker plane setup ssh           # asks for an existing SSH hostname or alias
docker plane setup ssh my-box --user robin --port 2222
docker plane setup fly           # create a Fly.io Docker host
docker plane setup codespace     # create or pick a GitHub Codespace
```

Use `docker plane --remote <name> setup <provider>` to name the remote (default:
the provider's name), and `docker plane setup <provider> --help` for a
provider's options. The providers accept the same options as under cargo-plane,
including `-y` / `--yes` for unattended setup. Setup finishes by registering a
Buildx builder for the remote and starting BuildKit on it.

Setup writes `.docker/plane.toml`: the nearest one upward from the current
directory, or a new one in the current directory. Commands merge that file over
`~/.config/docker-plane/config.toml` (`XDG_CONFIG_HOME` is respected). Setup
itself only reads and writes the project's file, so a global remote of the same
name is never copied into it:

```toml
remote = "box"              # default remote; optional with only one

[remotes.box]
provider = "ssh"            # defaults to the remote's name
build_environment = "docker"
host = "my-build-box"       # hostname or ~/.ssh/config alias
# user = "me"
# port = 22
# ssh_options = ["-i", "/home/me/.ssh/build-key"]

[remotes.fly]
provider = "fly"
build_environment = "docker"
app = "docker-plane-my-app-me"

[remotes.codespace]
provider = "codespace"
build_environment = "docker"
codespace = "my-codespace-name"
```

Pick another remote per invocation with `docker plane --remote <name> ...` or
`DOCKER_PLANE_REMOTE=<name>`. Remote names are letters, digits, underscores
and hyphens.

`build_environment = "docker"` is how a provider knows to prepare a Docker
host instead of a Rust one. docker-plane always sets it, so you may leave it
out of hand-written configs. The file is separate from cargo-plane's
`.cargo/plane.toml`: a project can have both, each with its own machines.

When setup creates `.docker/plane.toml`, it also adds it to `.docker/.gitignore`,
since the machines it describes are yours. Remove that line to share a remote
with your team.

## Providers

### SSH

```sh
docker plane setup ssh my-build-box --user builder --port 22
```

An existing machine that runs Docker. Install and start Docker there yourself
and let the SSH user use its socket (on most systems: add the user to the
`docker` group). Setup checks `docker info` over SSH and installs nothing;
Buildx then pulls the BuildKit image and starts its container on the host.
`--yes` only skips the hostname question. The host must already be in your
`known_hosts`, as connections don't prompt.

### Fly.io

```sh
docker plane setup fly
docker plane setup fly -y --region ams
```

A throwaway Docker host per project. Setup is the Fly provider's usual one
(flyctl, login, region, machine size, volume, idle timeout, SSH key, a cost
overview before anything is created); see the
[Fly provider's README](../cargo-plane-provider-fly/README.md). The differences
for docker-plane:

- the default app name is `docker-plane-<project>-<user>`, apart from a
  cargo-plane builder for the same project;
- the machine runs dockerd and sshd from
  [`image/Dockerfile.docker`](../cargo-plane-provider-fly/image/Dockerfile.docker),
  with Docker's data directory on the volume, so images and the BuildKit cache
  survive machine stops and image rebuilds;
- an open SSH connection counts as activity: Buildx holds one for the whole
  build, and the machine stops itself after the idle timeout once it's closed.

A Fly app holds either a cargo-plane builder or a docker-plane host. Pointing
one frontend at the other's app fails with an explanation; use separate apps,
or `--rebuild` to replace the machine's image (the volume is kept).

```sh
docker plane setup fly --rebuild
docker plane setup fly --eject ./fly-docker-host
docker plane setup fly --dockerfile ./fly-docker-host/Dockerfile --rebuild
```

`--eject` writes the default Dockerfile and entrypoint for you to change. Your
own image must keep its contract: sshd on port 2222 accepting the keys in
`SSH_AUTHORIZED_KEYS`, a Docker daemon, and exiting when idle.

### GitHub Codespaces

```sh
docker plane setup codespace
```

Uses `gh` to create a codespace for the project's repository, or to pick an
existing one, and reaches it through `gh codespace ssh`. The codespace needs a
Docker daemon and an SSH server. GitHub's default image has both. For your own
dev container, add them before creating or rebuilding the codespace:

```json
"features": {
  "ghcr.io/devcontainers/features/docker-in-docker:2": {},
  "ghcr.io/devcontainers/features/sshd:1": {}
}
```

Setup checks that Docker works in the codespace and tells you what's missing.
Unlike cargo-plane's setup, it does not edit your `devcontainer.json`. Whether
the Docker cache survives a rebuild of the dev container depends on its
configuration; stopping and starting keeps it. GitHub's idle timeout and
retention period apply.

### Local

```sh
docker plane setup local
docker plane build --load -t my-app .
```

Runs Buildx in your current Docker context, with your arguments as they are.
For shared scripts that call `docker plane build` on machines that should just
build locally. There's no machine to start or stop; `purge` removes the remote
from the config.

## Lifecycle

```sh
docker plane takeoff           # start the machine and prepare BuildKit
docker plane status            # the provider's state, without starting anything
docker plane land              # stop the machine; its cache is kept
docker plane purge             # delete what setup created, after asking
docker plane status fly        # the same as: docker plane --remote fly status
```

Builds start the machine when needed, so `takeoff` is optional. It returns once
the builder is ready and doesn't keep a connection open: the idle timeout
counts from there.

`purge` on Fly deletes the whole app with its volume, on Codespaces the whole
codespace including any work in it. On SSH and local it only removes the remote
from the config and, for SSH, the local builder registration. Every purge asks
first, in a terminal. An SSH host, its Docker data and the BuildKit container
stay; remove that container on the host
with `docker rm -f buildx_buildkit_<builder>0` if you want it gone. If the
remote is defined in both the project and the global config, purge removes the
project's definition.

## How it works

- The provider starts the machine and says how to reach it over SSH, as it
  does for cargo-plane.
- docker-plane registers a Buildx builder named `docker-plane-<hash>` with the
  `docker-container` driver and the remote's Docker daemon as its endpoint
  (`ssh://...`). The hash covers the remote's name and settings. Your Docker
  context and default builder are not changed.
- The provider's SSH options (Fly's proxy and host key alias, the Codespaces
  proxy command, your `ssh_options`) are applied through a temporary `ssh`
  wrapper on the PATH of the docker commands docker-plane runs. Nothing is
  written to `~/.ssh/config`.
- `docker buildx build --builder <name>` then runs with your arguments.

## Caveats

- Using the generated builder directly with `docker buildx --builder ...`
  doesn't start the machine and lacks the SSH options, so it only works for
  plain SSH hosts.
- Changing a remote's settings gives it a new builder name. The old
  registration stays until you remove it with `docker buildx rm --keep-daemon`.
- Without `--load`, `--push` or another output, a build leaves nothing behind
  but cache, as with any `docker-container` builder.
- The Fly.io and Codespaces paths are newer and less tested than SSH.

## License

MIT
