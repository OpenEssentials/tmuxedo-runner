# @tmuxedo/runner

The tmuxedo runner: keeps terminals and coding agents running on this machine and lets you reach
them from the tmuxedo web and mobile apps.

```sh
npm install -g @tmuxedo/runner
tmuxedo --version
```

Supported platforms: Linux x64 and arm64 (static builds, any distribution), macOS x64 and arm64.
npm installs the one binary for your platform from `@tmuxedo/runner-<os>-<cpu>`; nothing is
downloaded by an install script.

**Updating:** an npm install does not update itself. Run `npm update -g @tmuxedo/runner`.

The binaries are the ones published, with checksums and build attestations, on the
[GitHub Releases](https://github.com/OpenEssentials/tmuxedo-runner/releases) page. Source,
license and how to verify a release: https://github.com/OpenEssentials/tmuxedo-runner
