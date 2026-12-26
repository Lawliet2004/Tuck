# tuck

Install Linux apps from a URL or a file with one command. The installer is
deleted once the app is verified, and a failed or interrupted install is undone.

```sh
tuck https://example.com/app.tar.gz     # download and install
tuck ./app.zip                          # install a file, then delete it
tuck ./app.deb                          # the same, through apt
tuck ./App.AppImage                     # with a command and a menu entry
tuck curl -H "Authorization: Bearer $TOKEN" https://example.com/app.tar.gz

tuck list
tuck info app
tuck remove app
tuck doctor                             # check everything, repair what is safe
```

Useful flags: `--dry-run`, `--keep`, `-y`, `--name`, `--bin PATH[=COMMAND]`,
`--sha256 HEX`, `--menu`, `--no-menu`, `--unpack`. See `tuck --help`.

`tuck curl` takes tuck's options first, then any curl options. Unlike
`curl … | tuck -`, it knows whether the download succeeded.

## Install tuck

Download the binary for x86_64 from the Releases page, then:

```sh
sha256sum -c tuck-0.3.0-x86_64-linux.sha256
install -Dm755 tuck-0.3.0-x86_64-linux ~/.local/bin/tuck
```

## What 0.3 supports

- Tar archives (plain, gzip, xz, zstd, bzip2), zip archives and bare executables
- AppImages
- These go in your home folder and never need root. x86_64 is tested; the code
  allows for arm64, but that is untested
- `.deb` packages on Debian and Ubuntu, with dependencies, through apt and `sudo`

Not yet: Flatpak, updates.

## How it stays safe

- The file's content decides its type, never its name.
- Everything is unpacked and checked in a staging folder first.
- One atomic rename commits an install. If tuck is killed, the next command that
  changes something finishes or undoes the work.
- The installer is deleted only after the commit, and only if it is still the
  file that was checked.
- Commands tuck didn't create are never replaced.

### AppImages and menu entries

tuck reads an AppImage's name, icon and menu entry without running it. Graphical
apps from archives get a menu entry too; command-line tools don't.

AppImages need FUSE to start. Where that is missing, tuck unpacks the AppImage
instead, so it still works. `--unpack` does the same on request: the app starts
faster but takes more space. AppImages that use DwarFS can't be unpacked by
tuck, so they need FUSE and get a plain icon.

### Apps that use Chrome's sandbox

Ubuntu 24.04 and later stop apps outside its own packages from using the
sandbox that Electron apps and browsers rely on. tuck warns when this applies.
tuck never turns the sandbox off, though some apps' own menu entries do. To allow one app, create
`/etc/apparmor.d/tuck-APP` as root, with your own user name and app name:

```
abi <abi/4.0>,
include <tunables/global>
profile tuck-APP /home/USER/.local/share/tuck/apps/APP/** flags=(unconfined) {
  userns,
}
```

Then run `sudo apparmor_parser -r /etc/apparmor.d/tuck-APP`. This follows Ubuntu's
documented approach, but has not been tested with tuck.

### Debian packages

apt and dpkg do the work and own the files, so `apt upgrade` still applies.
tuck adds a plan before, a check of dpkg's own status after, and an undo:

- It refuses anything that would remove other packages or install an older version.
- If a new install fails, exactly the packages it added are removed again.
- If an upgrade fails, the old version is reinstalled when apt can still
  download it. When it can't, tuck warns before starting.
- dpkg has no true transactions. If a package's scripts leave something that
  can't be undone, tuck exits with status 3 and prints the repair command.

A checksum or HTTPS shows a file arrived intact, not that its author is
trustworthy. Install only what you trust: a
`.deb` runs its own scripts as root.

## Files

| Path | Holds |
|---|---|
| `~/.local/share/tuck/apps` | Installed apps |
| `~/.local/state/tuck` | Records and the recovery journal |
| `~/.local/bin` | Links to commands |
| `~/.local/share/applications` | Links to menu entries, named `tuck-APP.desktop` |

`XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_BIN_HOME` are respected.

## Development

```sh
cargo test --features failpoints          # needs squashfs-tools and curl
cargo clippy --all-targets --all-features -- -D warnings
tests/real-apps.sh <tuck binary> <folder> # see the header of the script
tests/deb.sh                              # containers only; see its header
```

For a static binary, run `cargo build --release` in the `rust:alpine` image.

## License

[MIT](LICENSE)
