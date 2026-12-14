# Run Any Repo

Preview a public GitHub repository or run a local project in an offline Podman container. Supports Python, Node.js, shell, and Rust projects.

![Verified Express preview: Node.js, node index.js, network off; no code executed.](docs/preview.svg)

## Quick start

Download the Linux x86-64 ZIP from [Releases](../../releases/latest). It also works in WSL2 on x86-64 Windows. Extract it and open a Linux or WSL terminal in the extracted folder. Rust is not required.

```sh
chmod +x run-any-repo
./run-any-repo --gui
```

Paste a public GitHub URL and click **Run**, or click **Choose Folder**. Open **Options** to preview, choose a runtime, set a timeout, or approve an image download.

The desktop app needs Zenity and a graphical Linux or WSLg session. Running a project needs [rootless Podman 5.4+](https://podman.io/docs/installation) with systemd and cgroup v2; run as a regular user, not with `sudo`. Fetching a public GitHub project needs `curl`.

## Command line

```sh
# Inspect the launch plan. Podman is not needed.
./run-any-repo examples/python --plan
./run-any-repo https://github.com/expressjs/express --ref 4.18.2 --plan

# Download the selected runtime image if needed, then run the project offline.
./run-any-repo examples/python --pull

# Choose an exact runtime and command.
./run-any-repo ./my-project --runtime python --timeout 60 -- python tools/main.py
```

To build from source, use `cargo build --locked --release` (Rust 1.85+), then replace `./run-any-repo` with `./target/release/run-any-repo` in the examples.

## What it can run

- **Supported:** conventional entry points in Python, Node.js, shell, and Rust projects. Use `--ref` to pin a public GitHub commit, tag, or branch.
- **Not automatic:** dependency installation, Dockerfile builds, private repo authentication, Git submodules, Git LFS, or exposing an application port. Use `--image REGISTRY/PATH:TAG` with a trusted image that already has the required runtime and dependencies. It must include `/bin/sh`, `mkdir`, and `cp`.
- **Isolation:** project code has no network and runs as an unprivileged container user on a staged copy. The original project directory is not mounted. Use a separate disposable VM for unknown code; a container still shares the host kernel. Do not select a folder containing secrets.
- **Limits:** the default timeout is 30 seconds (range: 1–300). Timeout returns exit code 124. Logs and resources are bounded. If Podman or its required isolation is unavailable, the app refuses to execute project code on the host.

## Testing

Use `cargo test --locked` for the standard test suite. [GitHub Actions](../../actions) also runs six real rootless Podman smoke tests against the bundled examples.
