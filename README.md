# Run Any Repo

Preview a public GitHub repository or run a local project in an offline Podman container. Supports Python, Node.js, shell, and Rust projects.

![Verified Express preview: Node.js, node index.js, network off; no code executed.](docs/preview.svg)

## Windows app

1. Download the **Windows x64 MSI** from the Windows preview on [Releases](../../releases). Install it and open **Run Any Repo** from Start.
2. Paste a public GitHub repository URL. **Preview** shows the launch plan without running project code. **Run** prepares the environment and starts the project.
3. On the first run, review the setup prompt. The app uses a dedicated Ubuntu 26.04 distribution in WSL2 and installs the runtime tools there. Windows can ask for administrator approval, a reboot, or initial Ubuntu account setup. Reopen Run Any Repo after completing any of these steps.

This is a preview for **Windows x64**. The installer, desktop window, and local preview are tested independently of WSL. Project execution requires Windows virtualization and a working WSL2 Linux session. After setup, **Run** downloads a missing image for the detected runtime and runs the project with networking disabled inside its container.

For supported Python projects, **Run** also prepares pinned, universal wheels from PyPI. Put an exact version for every needed package, including transitive dependencies, in `requirements.txt`, for example `idna==3.10`. Project code and the wheel installer still run without network access. Other dependency layouts may need a prebuilt image.

The MSI does not enable WSL, download a Linux distribution, or install system features by itself. Uninstalling the MSI does not delete WSL data. Do not unregister the dedicated distribution unless you intend to delete its data.

## Linux and WSL command line

Download the Linux x86-64 ZIP from the [latest stable release](../../releases/latest). It also works in WSL2 on x86-64 Windows. Extract it and open a Linux or WSL terminal in the extracted folder. Rust is not required.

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

# Download supported pinned Python wheels, then install and run offline.
./run-any-repo examples/python-deps --pull --prepare-dependencies

# Choose an exact runtime and command.
./run-any-repo ./my-project --runtime python --timeout 60 -- python tools/main.py
```

To build from source, use `cargo build --locked --release` (Rust 1.85+), then replace `./run-any-repo` with `./target/release/run-any-repo` in the examples.

## What it can run

- **Supported:** conventional entry points in Python, Node.js, shell, and Rust projects. Use `--ref` to pin a public GitHub commit, tag, or branch.
- **Not automatic:** dependencies outside the supported Python wheel format, Dockerfile builds, private repo authentication, Git submodules, Git LFS, or exposing an application port. For projects that need extra libraries, the Linux CLI accepts `--image REGISTRY/PATH:TAG` with a trusted image that already has the required runtime and dependencies. It must include `/bin/sh`, `mkdir`, and `cp`.
- **Isolation:** project code has no network and runs as an unprivileged container user on a staged copy. The original project directory is not mounted. Use a separate disposable VM for unknown code; a container still shares the host kernel. Do not select a folder containing secrets.
- **Limits:** the default timeout is 30 seconds (range: 1–300). Timeout returns exit code 124. Logs and resources are bounded. If Podman or its required isolation is unavailable, the app refuses to execute project code on the host.

## Testing

Use `cargo test --locked` for the standard test suite. [GitHub Actions](../../actions) also runs six real rootless Podman smoke tests against the bundled examples.
