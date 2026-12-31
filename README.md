# Putio CLI - list file URLs.

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](./LICENSE)

Implements a library for put.io API access as well as a CLI tool that lists
file download URLs. When a file in the current directory has the same name as
one on put.io, the local file is moved to `completed/` and the put.io copy is
deleted to free up allocated space.

## Install

On a Mac (or Linux) with [Homebrew](https://brew.sh), this installs putio and
rclone, which it downloads with:

```sh
brew install ukanga/tap/putio
putio setup
```

`putio setup` then asks which put.io folders to download, and where to
([Setup](#setup)).

Without Homebrew, each [release](https://github.com/ukanga/putio/releases) has
putio for Apple silicon and Intel Macs and for Linux (x86_64 and arm64); put
`putio` somewhere on your `PATH` and install rclone. A Mac refuses to open a
program downloaded in a browser that is not signed by an Apple developer;
`xattr -d com.apple.quarantine putio` lets it run. Or build it:
`cargo install --git https://github.com/ukanga/putio --features keyring`.

## The token

Get a token on put.io's [API page](https://app.put.io/oauth): click **Create
App**, give it any name and save, then click the key icon next to the app and
copy its OAuth token.

A put.io token does not expire and the v2 API exposes no scoping, so it is a
full-account credential: anything holding it can list, download and delete
everything in the account. It is never a command-line flag — that would put it
in `ps` output and in shell history for good — and it is sent only in an
`Authorization` header, never in a URL. `putio` looks for it in these places,
in this order, and uses the first that answers:

**1. A command** (`--token-command`, `$PUTIO_TOKEN_COMMAND`) — the first line
of its stdout. This is the one to reach for, because it keeps the token in
whatever you already trust with secrets:

```sh
putio <folder-id> --token-command 'pass putio/token'
putio <folder-id> --token-command 'gpg -qd ~/.putio.gpg'
putio <folder-id> --token-command 'op read op://private/putio/token'
```

It runs through the shell, and inherits stdin and stderr, so pinentry and other
prompts still work. A command that fails is an error — `putio` will not quietly
fall back to a weaker source you did not ask for.

**2. A file** (`--token-file`, `$PUTIO_TOKEN_FILE`) — the first line of a file
that must not be readable by group or others, the way ssh insists on a private
key. This is also how systemd hands a secret to a unit:

```ini
[Service]
LoadCredential=putio-token:/etc/putio/token
Environment=PUTIO_TOKEN_FILE=%d/putio-token
```

**3. `$PUTIO_TOKEN`** — what containers and CI want:

```sh
export PUTIO_TOKEN=<your token>
```

Convenient, and the loosest of the four. `export` in a shell profile leaves the
token in a plaintext dotfile and hands it to every child process — including the
`aria2c` in the pipelines below. On Linux it is not visible to other users
(`/proc/<pid>/environ` is readable only by its owner) and never shows up in
`ps`, but `docker inspect` prints a container's environment.

**4. `~/.config/putio/token`** (or `$XDG_CONFIG_HOME/putio/token`), mode 0600.
The no-arguments default:

```sh
install -m 600 /dev/null ~/.config/putio/token
printf '%s\n' '<your token>' > ~/.config/putio/token
```

**5. The OS keyring**, if built with `--features keyring` — Keychain on macOS,
Credential Manager on Windows, Secret Service (gnome-keyring, kwallet) on
Linux:

```sh
cargo install putio --features keyring
pass putio/token | putio --login   # reading from stdin keeps it out of history
putio --logout                     # forget it again
```

It comes last and is optional on purpose: a cron job or a container has no
keyring service to talk to, and a missing or locked keyring there falls through
to the message listing every source rather than a D-Bus error.

**If a token leaks**, deleting it locally is not enough — `putio --logout` does
not revoke anything. Revoke it on the
[API page](https://app.put.io/oauth) and issue a
new one.

In Docker, pass the token in at run time rather than baking it into an image.
The image, `ghcr.io/ukanga/putio`, runs `putio` and includes rclone:

```sh
docker run --rm --env-file ~/.config/putio/env ghcr.io/ukanga/putio <folder-id>
docker run --rm -v ~/.config/putio/token:/token:ro \
    -e PUTIO_TOKEN_FILE=/token ghcr.io/ukanga/putio <folder-id>
```

For `putio sync`, mount the configuration and every destination at the paths
the configuration names:

```sh
docker run --rm \
    -v ~/.config/putio:/config:ro \
    -e PUTIO_TOKEN_FILE=/config/token -e PUTIO_CONFIG=/config/config.toml \
    -v /media/tv:/media/tv \
    ghcr.io/ukanga/putio sync
```

Note that the download URLs `putio` prints are themselves short-lived
credentials: anyone who has one can fetch the file without a token. They end up
in shell history and in the command line of whatever downloads them, which is
visible to other users on a shared host.

## Setup

The quickest start, on a Mac or anywhere else:

```sh
putio setup
```

It first checks that rclone, which does the downloading, is installed; if not,
it offers to install it with Homebrew, or says where to get it, before asking
anything. Then it asks a few questions and does the rest:

1. **The put.io login.** If a saved token works it is used. Otherwise it asks
   you to paste one (typing is hidden), checks it with put.io and saves it to
   `~/.config/putio/token`, readable only by you.
2. **Which folders to download.** Pick from your put.io folders by number, or
   paste a folder's link.
3. **Where each one goes.** The suggestion is `~/Downloads/put.io/<folder>`.
4. **A last check.** putio deletes each file from put.io once it is safely
   downloaded; setup asks before going ahead.

It then writes the configuration below (keeping an old one as
`config.toml.bak`), and on a Mac offers to download every hour from then on
([Schedule](#schedule)).

## Sync

`putio sync` brings put.io folders down with [rclone](https://rclone.org): for
each folder in a configuration file it downloads what is on put.io, moves each
finished file into a destination folder, and deletes put.io's copy. Whatever picks the files up
from there (a media server, an organizer, nothing at all) is up to you; putio
only delivers into a folder.

The configuration lives beside the token, at `~/.config/putio/config.toml` (or
`$XDG_CONFIG_HOME/putio/config.toml`, or `--config PATH`, or `$PUTIO_CONFIG`):

```toml
notify = true                           # macOS notifications; the default

[[folder]]
name = "TV Shows"                       # for logs; optional
putio_id = 123456789                    # app.put.io/files/<id>
destination = "/media/tv"
file_type = "VIDEO"                     # optional
max_per_run = 1                         # optional; unlimited when absent
delete_types = ["ARCHIVE", "IMAGE", "TEXT", "FILE"]
delete_names = ["readme.*", "sample.*", "*.sample.*"]  # optional; see below

[[folder]]
name = "Movies"
putio_id = 987654321
destination = "~/Movies/put.io"
layout = "mirror"                       # keep put.io's subfolders; default "flat"
after = "/usr/local/bin/rescan-movies"  # optional; see below

[rclone]                                # optional
path = "/usr/bin/rclone"                # found automatically when absent
streams = 10                            # connections per file
```

rclone has to be installed (`brew install rclone` on a Mac, `pacman -S rclone`
on Arch, or a download from rclone.org). `putio` looks for it next to itself,
on `PATH`, then in `/opt/homebrew/bin` and `/usr/local/bin`. It is run with the
token in its environment and an in-memory configuration, so it needs no
`rclone config` and leaves your own rclone setup alone.

```sh
putio sync          # prints each delivered file's path
```

How it behaves:

- **A file appears in the destination only when it is complete.** It is
  downloaded into `<destination>/.putio-incoming/<id>.part` and moved into place
  with a rename, so nothing watching the destination sees half a file. Set
  `staging` to keep downloads in progress somewhere else, on the same drive.
- **Downloads are fast and checked.** rclone uses `streams` connections per
  file, since put.io limits each one (about 1 MB/s each in testing), checks the
  result against put.io's checksum, and retries failed parts. An interrupted
  file starts again on the next run.
- **Retries are logged as warnings**, so throttling shows up: put.io answering
  HTTP 429 or 5xx, a dropped connection, and rclone's own retries. Of rclone's
  other output only its errors and notices are kept. putio masks your token. It
  also masks everything after the `?` in a link, because a download link has its
  own token there.
  `grep WARN ~/Library/Logs/putio/sync.log` lists them on a Mac.
- **Files rclone cannot name exactly are skipped**, with a warning: two files
  of the same name in one put.io folder, and names with `/`, `\` or control
  characters.
- **A missing destination is skipped, not created.** It is most often an
  unplugged drive, and creating it would fill the disk under the mount point.
- **Nothing is overwritten.** A file already at the destination with put.io's
  size counts as delivered and put.io's copy is deleted; one with a different
  size is left alone, with a warning.
- **`delete_names` deletes junk without downloading it.** putio deletes a file
  from put.io if its whole name matches a pattern, even if the file is a real
  episode with an odd name. It then deletes any put.io folders left with
  nothing in them. Patterns ignore case, and `*` stands for any text. If
  `file_type` is set, putio checks only files of that type. If you leave
  `delete_names` out, putio deletes videos named `readme.*` or `sample.*`, and
  still downloads documents such as `readme.txt`. Your own list replaces that
  default, and `delete_names = []` turns it off. putio compares names and does
  not scan for viruses, so it still downloads malware that is named like an
  episode.
- **`after` runs a command of yours** once a run has delivered files into that
  folder, for example to tell a media server to rescan. It runs with `sh -c`,
  gets the delivered paths as `"$@"`, and `PUTIO_FOLDER` and
  `PUTIO_DESTINATION` in its environment. If it fails, the folder counts as
  failed; the files stay delivered.
- **On a Mac, notifications** say when files arrive, when a folder's sync
  fails, and when a destination is missing (most often an unplugged drive).
  Common failures are put in plain words: put.io refusing the login, no
  internet, put.io having trouble, a full disk, rclone not installed. The log
  keeps the full error. A failure or a missing drive is announced once, not on
  every run while it lasts, and again if the reason changes or after it has
  cleared. Set `notify = false` at the top of the file to turn them off.
- **One folder failing does not stop the others**; the command exits non-zero
  if any failed.
- **Every file in the folder is considered.** `per_page` (default 10) is only
  how many entries each put.io listing request asks for. `putio sync` keeps
  asking until it has them all.
- **A put.io folder is deleted once it is empty**, and so are the folders around
  it, up to the one you sync. putio keeps a folder with anything left in it,
  including files it does not download, such as an `.nfo` when `file_type` is
  `VIDEO`. Use `delete_types` or `delete_names` to remove those.

## Schedule

On a Mac, `putio schedule` runs `putio sync` on its own, with no plist to edit:

```sh
putio schedule install            # now, then every hour from login on
putio schedule install --every 2h # or 30m, 90m, ...; again to change it
putio schedule status             # is it on, how did the last run go
putio schedule remove             # stop
```

`install` checks first that the configuration loads, that rclone is found and
that the token is stored where a scheduled run can read it: a token file, the
keychain (`putio --login`), or `--token-file` / `--token-command` given before
`schedule`, which the scheduled run reuses. A token only in `$PUTIO_TOKEN` is
refused, since a scheduled run does not see your shell's environment.

It installs a launchd LaunchAgent, `~/Library/LaunchAgents/putio.sync.plist`:

- Each run is wrapped in `caffeinate -i`, so the Mac does not fall asleep
  mid-download. Closing the lid still puts it to sleep; the next run picks up.
- A run is never started while the previous one is still going, and runs
  missed while the Mac slept become one run when it wakes.
- The first run starts as soon as it is installed, and at each login.
- Scheduled runs do not see your shell's `PATH`, so the folder `install`
  found rclone in (`~/.local/bin`, say) is searched first. Moved rclone? Run
  `install` again.
- Output goes to `~/Library/Logs/putio/sync.log`, which Console shows.

On Linux, use a systemd user timer instead:

```ini
# ~/.config/systemd/user/putio.service
[Service]
Type=oneshot
Environment=RUST_LOG=info
ExecStart=%h/.local/bin/putio sync

# ~/.config/systemd/user/putio.timer
[Timer]
OnBootSec=5min
OnUnitActiveSec=1h
Persistent=true

[Install]
WantedBy=timers.target
```

```sh
systemctl --user enable --now putio.timer
```

## Usage

**List download URLs for every file in a folder:**

```sh
putio <folder-id from app.put.io/files/folder-id>
```

**Filter to a specific put.io file type** (e.g. only videos):

```sh
putio <folder-id> --file-type VIDEO
```

The accepted types are `VIDEO`, `AUDIO`, `IMAGE`, `ARCHIVE`, `PDF`, `TEXT` and
`FILE`; anything else is rejected before any request is made. `FOLDER` is not
one of them, because deleting a folder on put.io deletes everything inside it.
`--file-type` and `--delete-type` are mutually exclusive.

**Limit how many URLs are printed** (e.g. one URL at a time):

```sh
putio <folder-id> --file-type VIDEO --max-display 1
```

`--per-page` sets how many entries each put.io listing request asks for
(default 1). Raising it looks at more files per run; `--max-display` still caps
how many URLs are printed.

**Pipe the URLs to `aria2c` to download them:**

```sh
putio <folder-id> --file-type VIDEO \
    | xargs aria2c -x 5 --auto-file-renaming=false --allow-overwrite=false
```

**Download then clean up** — running the same command after `aria2c` finishes
detects the local files, deletes them from put.io, and moves them to `completed/`:

```sh
putio <folder-id> --file-type VIDEO \
    | xargs aria2c -x 5 --auto-file-renaming=false --allow-overwrite=false \
    && putio <folder-id> --file-type VIDEO
```

**Cleanup mode** — delete unwanted file types from put.io without downloading
anything (repeatable):

```sh
putio <folder-id> --delete-type ARCHIVE --delete-type IMAGE
```

**You can also combine this with the [Filesystem Librarian
tool](https://github.com/jasonrogena/librarian)** to move the downloaded files
to your preferred location:

```toml
[libraries.tvshows]
command = """
mkdir -p ./Done && mv "{{ file_path }}" ./Done/
"""

  [libraries.tvshows.filter]
  directories = [ "./completed" ]
  mime_type_regexs = [ "application/x-matroska" ]
```

Then chain everything together:

```sh
putio <folder-id> --file-type VIDEO \
    | xargs aria2c -x 5 --auto-file-renaming=false --allow-overwrite=false \
    && putio <folder-id> --file-type VIDEO \
    && fs-librarian single-shot librarian.toml
```
