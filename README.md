# Run Any Repo

Preview a GitHub repository, then run supported projects in a local, offline Podman container.

![Verified Express preview: Node.js, node index.js, network off; no code executed.](docs/preview.svg)

أداة **Rust** محلية: أعطها مجلد مشروع أو رابط GitHub عام. تحاول تحديد نقطة التشغيل وتنفذ الأمر داخل حاوية Podman معزولة عن الشبكة. تقدر أيضًا تعرض الخطة قبل تشغيل أي كود.

## تشغيل سريع على Linux أو Windows (WSL2)

1. جهّز [Podman](https://podman.io/docs/installation) **rootless** إصدار 5.4 أو أحدث في Linux أو داخل نفس توزيعة WSL2 اللي بتشغّل منها الأداة. تحتاج بيئة cgroup v2 فيها systemd، وما بتشغّل الأداة بـ `sudo`. للوصول إلى روابط GitHub تحتاج `curl`. للواجهة الرسومية تحتاج `zenity` وجلسة سطح مكتب أو WSLg.
2. نزّل المصدر وافتح الطرفية **من داخل Linux أو WSL** في مجلد `run-any-repo-rust`. ابنِ من المصدر بـ `cargo build --locked --release` ثم جرّب `./target/release/run-any-repo --version`.
3. افتح الواجهة بـ `./target/release/run-any-repo --gui`. ألصق رابط GitHub أو اختر مجلدًا محليًا، ثم اختر **Run offline** واضغط **Go**. تحتاج صورة التشغيل موجودة مسبقًا أو تختار **Run + allow image pull** للمرة الأولى.

## Examples

```sh
# Preview only: no Podman or runtime image required
./target/release/run-any-repo examples/python --plan
./target/release/run-any-repo https://github.com/expressjs/express --ref 4.18.2 --plan

# Run included, dependency-free examples in rootless Podman
./target/release/run-any-repo examples/python --pull
./target/release/run-any-repo examples/node --pull
./target/release/run-any-repo examples/shell --pull
./target/release/run-any-repo examples/rust --pull

# Choose an exact runtime and command when auto-detection cannot pick one
./target/release/run-any-repo ./my-project --runtime python --timeout 60 -- python tools/main.py
```

The runtime can be `auto`, `python`, `node`, `shell`, or `rust`. Use `--ref` to select a GitHub commit, branch or tag. Prefer a commit ID for repeatability. If the repository needs a different runtime version or preinstalled dependencies, pass an OCI image you trust with `--image REGISTRY/PATH:TAG`. Custom images must contain /bin/sh, mkdir, and cp, and include your runtime or dependencies. Use a pinned digest when reproducibility matters.

## Scope and isolation

- This runs supported projects, not literally every repository. It does not install arbitrary dependencies, run Dockerfiles, log in to private repositories, fetch submodules/LFS, or expose a long-running web service.
- Public GitHub snapshots can be downloaded on the host. `--pull` permits downloading a runtime image. Neither grants network access to project code. Project execution uses a staged copy; it cannot write back to the original checkout.
- The runner requires local rootless Podman, an unprivileged container user, default seccomp, and resource controls. Runtime network, host credentials and container sockets are not exposed. It fails closed if the required setup is missing.
- A container shares the host kernel. Use a patched runtime and a separate disposable VM for code from unknown parties. Choose project directories without secrets. Use only trusted images.
- By default a run is limited to 30 seconds. `--timeout` takes 1–300 seconds. Exit 124 means timeout. Logs are bounded. The UI is local, not a hosted endpoint.

## Verification

GitHub Actions runs the Rust test suite and a separate smoke test with real Podman on the included fixtures. Check the Actions tab for the current result. Do not treat a successful preview as a successful container run.

```sh
cargo test --locked
# On a supported rootless Podman machine, warm the four runtime images first:
podman pull docker.io/library/python:3.12-slim
podman pull docker.io/library/node:22-bookworm-slim
podman pull docker.io/library/debian:bookworm-slim
podman pull docker.io/library/rust:1-bookworm
RAR_TEST_PODMAN=1 cargo test --locked --test podman_smoke -- --ignored
```
