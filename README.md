# dockvault

A terminal UI and a cron-friendly CLI that backs up the data of services running in Docker, on
this machine or on a server over SSH: **Postgres**, **MySQL/MariaDB** and **MongoDB** as proper
dumps, **Redis** as a fresh RDB snapshot, **MinIO** as an incremental object mirror, and everything
else that keeps data in named volumes (uploads, …) as compressed tar archives. Backups are verified,
can be test-restored and copied off-site. Docker Compose, Docker Swarm and plain containers are all
supported.

```
 dockvault  v0.7.0 · host: local · Docker 29.1.3        1 selected · 19 of 55 services · databases & storage · step 1/5
┌ Services ──────────────────────────────────────────────────────────┐┌ Details · mc_redmine/db ─────────────┐
│      SERVICE                     KIND      ORIGIN    IMAGE         ││Container  mc_redmine-db-1 · c555fb… │
│> [x] mc_redmine/db               postgres  compose   postgres:15   ││Kind       postgres                   │
│  [ ] mc_postgres                 postgres  swarm     pgvector:pg16 ││Mounts                                │
│  [ ] kiwi/db                     mysql     compose   mariadb       ││  volume mc_redmine_pgdata → /var/…   │
│  [ ] mc_redis                    redis     swarm     redis:7       ││                                      │
│  [ ] mc_ai_pm/minio              minio     compose   minio/minio   ││                                      │
└────────────────────────────────────────────────────────────────────┘└──────────────────────────────────────┘
 ↑↓ move   space select   enter back up   a show volumes   d hide details   q quit
```

## Contents

- [Install](#install)
- [Using the TUI](#using-the-tui)
- [Command line (cron, scripts)](#command-line-cron-scripts)
- [Nightly backups](#nightly-backups)
- [Configuration file](#configuration-file)
- [Remote hosts over SSH](#remote-hosts-over-ssh)
- [Off-site copies and encryption](#off-site-copies-and-encryption)
- [Notifications](#notifications)
- [Verify and test restore](#verify-and-test-restore)
- [What is backed up](#what-is-backed-up)
- [Backup layout](#backup-layout)
- [Restore](#restore)
- [Security](#security)
- [Limitations](#limitations)
- [Development and releases](#development-and-releases)

## Install

Requirements: Linux (x86_64 or aarch64), Docker, and a user that can talk to the Docker socket
(`sudo usermod -aG docker $USER`, then log in again).

```bash
git clone https://github.com/StanislavVovk/dockvault.git
cd dockvault
./install.sh
exec $SHELL          # or open a new terminal
dockvault
```

`install.sh`:

1. Downloads the prebuilt static binary of the latest GitHub release (with `curl`/`wget`, or with
   `gh` for a private repository) and checks its sha256. If there is no release yet, it builds
   from source with `cargo` (`--install-rust` installs Rust with rustup if it is missing).
2. Puts the binary into `~/.local/bin` (or `/usr/local/bin` with `--system`).
3. Adds that folder to `PATH` in the config of your shell (bash, zsh, fish, or `~/.profile`), once,
   so `dockvault` works in every new terminal. `--no-path` skips this.
4. Optionally sets up a nightly backup, see [Nightly backups](#nightly-backups).

`./run.sh` installs on first use and then starts the TUI.

To update: `git pull && ./install.sh`.

Packages are attached to every release as well:

```bash
# Debian / Ubuntu
curl -LO https://github.com/StanislavVovk/dockvault/releases/latest/download/dockvault_<version>_amd64.deb
sudo apt install ./dockvault_<version>_amd64.deb

# Arch Linux: the release has a ready PKGBUILD (dockvault-bin)
curl -LO https://github.com/StanislavVovk/dockvault/releases/latest/download/PKGBUILD
makepkg -si
```

All options: `./install.sh --help`.

## Using the TUI

Five screens, one after another:

| Step | Screen | What you do | Keys |
|---|---|---|---|
| 1 | **Select** | Pick services. The details pane shows image, origin and mounts; anonymous volumes are flagged. | `↑↓` move · `space` select · `enter` continue · `a` change view · `d` details · `h` history · `q` quit |
| 2 | **Destination** | Type the backup folder (default `~/backups`). Shows whether it is writable, free space and the folders that will be created. | type · `enter` review · `esc` back |
| 3 | **Review** | Preflight for every service: container running, dump tool present, login works, databases found, size estimate vs free space. Failed services must be fixed or skipped. | `↑↓` select · `x` skip service · `p` rerun checks · `+`/`-` services at a time · `w` save as profile · `enter` start · `esc` back |
| 4 | **Progress** | Overall gauge, one bar per service, live log. | `ctrl+c` / `c` cancel and clean up (again: quit now) |
| 5 | **Summary** | Result per service with size, time and folder; the error or warnings of the highlighted one. | `↑↓` select · `r` retry failed/cancelled · `enter` back to services · `q` quit |

**History** (`h`): every backup in the destination folder, newest first, with status, size and
type; `v` re-checks the highlighted one (sizes, sha256 and file structure) without blocking the UI.

**Save as profile** (`w` on Review): writes the selected services, the folder and the number of
parallel jobs into `config.toml` as `[profiles.<name>]`; the rest of the file is kept. Then
`dockvault backup --profile <name>` runs the same thing from cron.

**Views** (`a`): *databases & storage* (default: Postgres, MySQL/MariaDB, MongoDB, Redis, MinIO) →
*+ volumes* (anything with a writable named volume) → *all*. Selected services stay selected when
the view hides them. Each service is one row: old Swarm tasks and Compose replicas are merged and
the running container is used.

Service names: `project/service` for Compose, the service name for Swarm (`stack_service`), the
container name otherwise.

## Command line (cron, scripts)

```bash
dockvault backup --dest ~/backups [--keep-days 7] [--with-binds] [--skip-preflight] <service>...
dockvault backup --profile nightly             # services, folder and retention from the config
dockvault backup --jobs 3 --dest ~/backups a b c   # three services at a time
dockvault --host prod backup --profile nightly # Docker on another server over SSH
dockvault verify [--latest] ~/backups          # check sizes, sha256 and file structure
dockvault test-restore [--latest] ~/backups    # restore into a throwaway container and count tables
dockvault restore [--into <container>] [--with-users] [--yes] <backup folder>
dockvault download --list                      # backups on the off-site target
dockvault download --dest ~/restored <backup>  # get one back, decrypted and verified
```

- `<service>` is the backup folder name (`project_service` for Compose, the Swarm service name, or
  the container name) or the container name, e.g. `mc_redmine_db` or `mc_redmine-db-1`.
- The same preflight as the Review screen runs first. A problem with the destination (not
  writable, not enough space) stops the run; a problem with one service (not running, wrong
  password, unknown name) skips only that service.
- `--keep-days N` removes old backups, see [Retention](#retention).
- `SIGINT` and `SIGTERM` cancel cleanly: the running dump stops, unfinished files and helper
  containers are removed, and the manifest is marked `cancelled`. During the off-site copy the
  local backups are kept, the copy is reported as failed and the unfinished one is not listed by
  `download --list`.
- Progress (size, speed, time left for uploads) is one changing line in a terminal and one line per
  minute in a log file.
- `dockvault --version` prints the version.

Exit code `0` means every service was backed up completely. Anything skipped, failed, partial or
cancelled gives exit code `1` and a summary such as `2 ok, 0 failed, 1 partial, 1 skipped`.

## Nightly backups

```bash
./install.sh --schedule 03:00 --services "mc_redmine_db kiwi_db mc_postgres" --dest ~/backups --keep-days 7
sudo loginctl enable-linger $USER      # run the timer while you are logged out
```

This writes `~/.config/dockvault/nightly.env` (mode 600), a small script
`~/.local/bin/dockvault-nightly`, and a `systemd --user` timer (`Persistent=true`, so a missed
run happens after boot). Without systemd it adds a crontab line instead.

```bash
systemctl --user list-timers dockvault-nightly.timer
~/.local/bin/dockvault-nightly                       # run it now
tail ~/.local/state/dockvault/nightly.log
```

The nightly script also runs `verify --latest` every night and `test-restore --latest` every
Sunday, so a broken backup is noticed within a day.

### Retention

With `--keep-days N`, after a run and **for each service separately**:

- old backups are deleted only if that service got a fresh `ok` backup in this run;
- only folders named exactly `<service>_backup_YYYY-MM-DD_HHMMSS` are considered; the age comes from
  the date in the name; symlinks and other folders are never touched;
- the backup just made is never deleted;
- services that are not part of this run (removed from the schedule, other projects) keep all their
  backups;
- nothing is deleted after a cancelled run.

## Configuration file

`~/.config/dockvault/config.toml` (or `$DOCKVAULT_CONFIG`). Keep it `chmod 600`: the tool
warns if others can read it. Secrets are referenced as files, not written into the config.

```toml
[profiles.nightly]
services = ["mc_redmine_db", "kiwi_db", "mc_ai_pm_minio"]
dest = "/home/stas/backups"
keep_days = 7

[notify]
ping_url = "https://uptime.example.com/api/push/AbCdEf"   # Uptime Kuma push or healthchecks.io
telegram_bot_token = "123456:ABC..."
telegram_chat_id = "-1001234567890"
webhook_url = "https://hooks.example.com/backup"        # POST with a JSON summary
on_success = false                                      # Telegram/webhook only when something is wrong

[[offsite]]
name = "backup-server"
type = "sftp"
host = "backup.example.com"
user = "backup"
key_file = "/home/stas/.ssh/backup_ed25519"
known_hosts_file = "/home/stas/.ssh/known_hosts"
path = "/srv/backups/mateserver"
keep_days = 30
```

## Remote hosts over SSH

`--host` (or `-H`) works with every command and with the TUI:

```bash
dockvault --host ssh://stas@mateserver          # TUI for the Docker of that server
dockvault -H prod backup --profile nightly      # a name from [hosts]
```

```toml
[hosts]
prod = "ssh://stas@mateserver"
```

`DOCKER_HOST=ssh://…` works too. The connection uses your `ssh` (keys, agent, `~/.ssh/config`,
`known_hosts`; a new host key is accepted on first use, like `ssh -o StrictHostKeyChecking=accept-new`,
so connect once by hand with `ssh` to check the fingerprint) and needs the `docker` command and access
to the Docker socket on the server. A non-standard port goes into `~/.ssh/config`
(`Host mateserver` / `Port 2222`), the same as for `docker -H ssh://`.

Dumps and archives stream over SSH and are written on this machine. Differences from running on
the server itself:

- MinIO is copied as a volume (hot copy, a warning is shown): the object mirror needs local disk
  next to Docker;
- off-site copies use the Docker of this machine for the `rclone` helper;
- bind mounts (`--with-binds`) are not checked for existence before the run.

## Off-site copies and encryption

After a run, every successful backup is copied to each `[[offsite]]` target with
[rclone](https://rclone.org) running in a temporary `rclone/rclone` helper container, then compared
with the local copy (`rclone check`). `keep_days` applies the same per-service retention on the
remote side.

| `type` | Fields | Notes |
|---|---|---|
| `sftp` | `host`, `port`, `user`, `key_file` or `password_file`, `known_hosts_file` | without `known_hosts_file` the host key is not checked (a warning is shown) |
| `s3` | `provider` (`AWS`, `Cloudflare`, `Minio`, `Wasabi`, …), `endpoint`, `region`, `access_key_id`, `secret_access_key_file`, `bucket` | any S3-compatible storage |
| `b2` | `account`, `key_file`, `bucket` | Backblaze B2 |
| `rclone` | `remote` (`name:path`), `config_file` | any of rclone's 70+ backends from your own `rclone.conf` |

Every target also takes `name`, `path`, `keep_days` and `encrypt_password_file`. With
`encrypt_password_file`, the target is wrapped in rclone `crypt`: file contents **and names** are
encrypted before they leave the server. Keep that password somewhere other than the server; without
it the copies cannot be read.

To get a backup back, on this server or on a new one with the same config and secret files:

```bash
dockvault download --list                                        # what is on the target
dockvault download --dest ~/restored mc_redmine_db_backup_2026-12-22_202801
dockvault test-restore ~/restored
```

`download` decrypts and verifies the backup and makes it readable only by you. It never overwrites an
existing backup folder. Until it is verified the backup stays in `<name>.partial`; after an
interruption run the same command again: finished files are kept, an unfinished file starts over. With several `[[offsite]]` targets add
`--from <name>`. It always runs on this machine, `--host` has no effect.

Secrets are read from files and passed to rclone only through its environment.

## Notifications

After every `backup` and `test-restore` run:

- `ping_url` is always called: Uptime Kuma push URLs get `status=up|down&msg=<summary>`, other URLs
  (healthchecks.io) are pinged as is on success and with `/fail` on problems;
- Telegram and the webhook are used when something was skipped, failed, partial or cancelled, or on
  every run with `on_success = true`. Messages list the affected services and the reason, the size
  of every backup and what was copied off-site. Long errors are shortened, the full text is in the
  log.

Notifications are sent with `curl`, which reads URLs and tokens from stdin, so they do not appear
in the process list.

## Verify and test restore

- **Every backup is checked right after it is written**: Postgres archives must start with the
  `PGDMP` header, MySQL dumps must end with `-- Dump completed`, tar archives must have valid
  headers and an end marker. A file that fails is reported as `failed`, not `ok`.
- `dockvault verify` re-checks size, sha256 (stored in `manifest.json`) and structure later,
  for example after copying backups to another disk.
- `dockvault test-restore` starts a throwaway container from the same image, restores the dumps
  into it, counts the tables of each database and removes the container. Volume archives are
  verified instead.

## What is backed up

| Kind | Detected from | Backup | Credentials |
|---|---|---|---|
| **Postgres** | images `postgres`, `postgis`, `pgvector`, `timescaledb(-ha)`, `postgresql`, `citus` | `globals.sql.gz` (roles, `pg_dumpall --globals-only`) + one `pg_dump -Fc` file per database | `POSTGRES_USER` (default `postgres`), `POSTGRES_PASSWORD` or `POSTGRES_PASSWORD_FILE`; without a password the local socket is used |
| **MySQL / MariaDB** | images `mysql`, `mariadb`, `percona-server`, `mysql-server` | one `.sql.gz` per database (`--single-transaction --routines --triggers --events`), plus `users.sql.gz` (users and grants) on MariaDB | `MARIADB_ROOT_PASSWORD` / `MYSQL_ROOT_PASSWORD` (or `*_FILE`), else `MYSQL_USER` + `MYSQL_PASSWORD`; `mariadb-dump` or `mysqldump`, whichever the image has |
| **MongoDB** | images `mongo`, `mongodb`, `mongodb-community-server` | `dump.archive.gz`: `mongodump --archive` of all databases | `MONGO_INITDB_ROOT_USERNAME` / `MONGO_INITDB_ROOT_PASSWORD` (or `*_FILE`); the password goes to mongodump through a pipe, never in the command line |
| **Redis / Valkey / KeyDB** | images `redis`, `valkey`, `keydb`, `redis-stack(-server)` | `dump.rdb.gz`: a fresh `BGSAVE` snapshot, copied after it finished | `REDIS_PASSWORD` (or `VALKEY_` / `KEYDB_`, or `*_FILE`) via `REDISCLI_AUTH` |
| **MinIO** | image `minio` | `objects/` + `objects.sha256`: every bucket mirrored through the S3 API (see below) | `MINIO_ROOT_USER` / `MINIO_ROOT_PASSWORD` (or `*_FILE`) |
| **Other** | a writable named volume | `volumes/<volume>.tar.gz` for each such volume | — |
| **Bind mounts** | writable bind-mounted folders, only with `--with-binds` (or `with_binds = true` in a profile) | `volumes/<path>.tar.gz`; `.env*`, `*.pem`, `*.key` and SSH keys are left out | — |
| **Stateless** | no writable named volume | nothing | — |

If an image has no name (`sha256:…`), the service name is used to guess the engine
(`mate-cube-postgres` → Postgres).

Text dumps and archives are compressed with gzip while they are written (`.gz`); `pg_dump -Fc` is
already compressed. Every backup folder also gets `service.json`: image, command, ports, networks,
mounts, labels and the **names** of environment variables, so the service can be recreated. Values
of environment variables are never stored, and labels that look like secrets are redacted.

**MinIO** is not copied as a volume (its on-disk format is not consistent while it runs). Instead
`rclone` in a helper container that shares the MinIO network syncs every bucket into
`<dest>/.mirror/<service>/`: only new and changed objects are transferred. Each backup folder then
gets `objects/`, a snapshot made of hard links to the mirror, so a nightly snapshot of unchanged
data costs no extra disk space, plus `objects.sha256`. Hard-linked files are shared between
snapshots: if one is damaged on disk, all snapshots that contain it are; `verify` and `restore`
check every object's sha256 and refuse a damaged one. Users and policies (IAM) are not included.

Dumps run inside the service container with `docker exec`. Volumes are read by a temporary
`alpine:3` helper container that mounts the volume read-only, has no network and is always
removed; helpers left by a crashed run are removed on the next start.

Without a root password, MySQL/MariaDB backs up only the databases the app user can see, without
routines, events and users; the Review screen and the log say so.

## Backup layout

```
~/backups/
├── mc_redmine_db_backup_2026-11-29_030000/
│   ├── manifest.json
│   ├── service.json
│   ├── globals.sql.gz
│   ├── redmine.dump
│   └── postgres.dump
├── kiwi_db_backup_2026-11-29_030000/
│   ├── manifest.json
│   ├── service.json
│   ├── users.sql.gz
│   └── kiwi.sql.gz
├── mc_ai_pm_minio_backup_2026-11-29_030000/
│   ├── manifest.json
│   ├── service.json
│   ├── objects.sha256
│   └── objects/<bucket>/…
├── app_uploads_backup_2026-11-29_030000/
│   ├── manifest.json
│   ├── service.json
│   └── volumes/app_uploads.tar.gz
└── .mirror/                      (MinIO mirrors, reused every night)
```

All services of one run share the same timestamp. Folders are created with mode `700` and files
with mode `600`. Files are written as `*.partial` and renamed only after the dump finished
successfully.

`manifest.json`:

```json
{
  "tool": "dockvault 0.1.0",
  "service": "kiwi_db",
  "container": "kiwi_db",
  "image": "mariadb:latest",
  "strategy": "mysqldump all databases",
  "started_at": "2026-11-29T03:00:00+02:00",
  "finished_at": "2026-11-29T03:00:04+02:00",
  "status": "ok",
  "files": [{ "name": "kiwi.sql", "bytes": 26971 }],
  "warnings": [],
  "error": null
}
```

`status` is one of `ok`, `partial` (the data is there but something optional is missing, e.g.
Postgres roles; see `warnings`), `failed` (see `error`) or `cancelled`.

## Restore

```bash
dockvault restore ~/backups/kiwi_db_backup_2026-11-29_030000             # into the original container
dockvault restore --into kiwi_db_new ~/backups/kiwi_db_backup_…          # into another container
```

The plan is shown first and has to be confirmed (or pass `--yes`). The backup is verified before
anything is touched. Stop the application that writes to the database or volume first.

- **Postgres**: `globals.sql` (roles), then `pg_restore --clean --if-exists --create` per database:
  each database is dropped and recreated from the dump.
- **MySQL / MariaDB**: each `.sql` file is loaded; it recreates its database. `users.sql` is applied
  only with `--with-users`, because it also contains `root` and would reset its password on a
  different server.
- **MongoDB**: `mongorestore --drop`: every collection in the archive is replaced. Users and roles
  are applied only with `--with-users`.
- **MinIO**: every bucket in the backup is synced back through the S3 API; objects that are not in
  the backup are deleted from those buckets.
- **Volumes**: the volume is emptied and the tar archive is extracted into it. Bind-mounted folders
  are not emptied: files from the backup are written over, others (such as `.env`) stay.
- **Redis**: by hand, see Limitations.

Manual restore without the tool:

```bash
B=~/backups/mc_redmine_db_backup_2026-11-29_030000
docker exec -i <container> pg_restore -U postgres -d postgres --clean --if-exists --create < $B/redmine.dump
gunzip -c $B/kiwi.sql.gz | docker exec -i -e MYSQL_PWD=<root-password> <container> mariadb -uroot
docker run --rm -v <volume>:/data -v "$B/volumes":/backup:ro alpine:3 sh -c 'cd /data && tar -xzf /backup/<volume>.tar.gz'
```

## Security

- Passwords are read from the container environment or from secret files (`*_FILE`, e.g. Swarm
  secrets). They are passed to the dump only through the exec environment (`PGPASSWORD`,
  `MYSQL_PWD`), never as command-line arguments, and never written to logs, manifests or the screen.
- `.env` files and secret values are never part of a backup. Dumps do contain password hashes of
  database users (`globals.sql`, `users.sql`), which is why backups are private to your user.
- The tool only reads from services. It never stops, pauses or changes them.
- Log: `~/.local/state/dockvault/dockvault.log` (mode 600). `DOCKVAULT_LOG_FORMAT=json` writes one
  JSON object per line (for Loki, Vector, Promtail…); every finished backup is an
  `"event":"backup_done"` line with `host`, `service`, `strategy`, `status`, `bytes`, `seconds` and
  `error`. `DOCKVAULT_LOG` sets the filter (default `dockvault=debug,bollard=warn`). Secrets never
  reach the log.

## Limitations

- Swarm tasks on other nodes are reached by pointing `--host` at that node.
- Redis is restored by hand (stop it, put `dump.rdb` into its data folder, start it).
- MinIO users and policies (IAM) are not backed up; export them with `mc admin cluster iam export`.
- Encryption applies to off-site copies; local copies rely on folder permissions.
- MySQL users and grants are saved only for MariaDB (`users.sql`); on MySQL recreate them by hand.
- Services run one after another unless `--jobs N` (or `+` on Review) is used.

## Renamed from infra-checker

Until v0.5 the tool was called `infra-checker`. After updating:

- `~/.config/infra-checker/config.toml` is still read while `~/.config/dockvault/config.toml` does
  not exist; move it when convenient (`mv ~/.config/infra-checker ~/.config/dockvault`);
- `install.sh` leaves `infra-checker` as a link to `dockvault`, so existing cron lines and scripts
  keep working; only `./install.sh --schedule …` replaces the old `infra-checker-nightly` timer (a plain
  `./install.sh` leaves it running through the link);
- helper containers left by an old version are cleaned up as before.

## Development and releases

```bash
cargo run                      # TUI
cargo test                     # unit tests
cargo build && ./tests/e2e.sh  # end-to-end: real Postgres, MariaDB, Mongo, Redis, MinIO, volumes
cargo clippy --all-targets -- -D warnings
```

`tests/e2e.sh` starts its own `dv-ci-*` containers and removes them at the end; CI runs it on
every push.

A release is built by GitHub Actions when a `v*` tag is pushed: tests run, then static musl
binaries for x86_64 and aarch64, `.deb` packages and a `PKGBUILD` are attached to the release.
The tag must match `version` in `Cargo.toml`:

```bash
git tag "v$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)" && git push origin --tags
```

## License

[MIT](LICENSE)
