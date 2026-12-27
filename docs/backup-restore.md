# Backup and Restore

## Back up and restore

`install.sh` installs `/opt/spawnbox/backup.sh` and a systemd timer,
`spawnbox-backup.timer`, that runs it each day on the primary. Workers
are not backed up: their state comes from the primary.

### What a backup contains

Each backup is one file, `spawnbox-<UTC time>.tar.gpg`. It is a tar
archive, encrypted with gpg (AES-256) under a passphrase. It contains:

- The database: a copy of `spawnbox.db` made with `sqlite3 VACUUM INTO`, or,
  with `--database-url`, a `pg_dump` of the Postgres database. This has
  the tenants, keys, templates and their specs, sandbox records and start
  records, events, volumes records, the fleet and the encrypted secrets
  and env.
- `secrets.key` (or the `--secrets-key-file`). Without it, the secrets,
  the env of sandboxes and the CA keys in the database cannot be read.
- `session.key`, the egress CA and, on a fleet, the fleet CA. With the
  same fleet CA, the workers trust the restored primary.

A backup does not contain:

- Template builds. At the next start, the server builds the templates
  again from their specs. A template made with `:snapshot` cannot be
  built again; it works only if a [build store](#keep-builds-in-an-object-store)
  has its build.
- The memory and disk files of paused sandboxes. After a restore,
  persistent sandboxes become `cold` and start again at the next call;
  ephemeral paused sandboxes become `failed`.
- The data in volumes. Back up each volume with
  [`POST /v1/volumes/{name}/backups`](api-reference.md#volume-backups).
  The database backup has the records and keys of the volume backups.
  Without `secrets.key`, a volume backup cannot be read.
- `host-id`. A restored primary is a new host, so it fences the
  persistent sandboxes of the old one, as at a failover.

### The keys

> [!WARNING]
> `secrets.key` decrypts everything that Spawnbox encrypts in the
> database. Never keep a plain copy of `secrets.key` in the same place as
> a database dump. `backup.sh` puts both in one encrypted file, so that
> they are never stored in plain.

- `install.sh` makes a random passphrase in
  `/etc/spawnbox/backup.passphrase` (mode `0600`). **Copy it now to a safe
  place that is not this host and not the backup target**, such as a
  password manager. Without the passphrase, the backups cannot be read.
  If you lose the host, you need the passphrase and a backup.
- The passphrase is used only to read and write backups. To change it,
  write a new one into the file. Older backups still need the old one.
- Keep `/etc/spawnbox/spawnbox.env` too, or know its flags. It is not in
  the backup.

### Settings

Set these in `/etc/spawnbox/backup.env`. `install.sh` writes it once and
keeps it on upgrade.

| Setting | Default | Meaning |
| --- | --- | --- |
| `SPAWNBOX_BACKUP_TARGET` | `/var/backups/spawnbox` | A directory, or `s3://bucket/prefix`. S3 needs the `aws` CLI and credentials, for example an instance role. |
| `SPAWNBOX_BACKUP_KEEP` | `14` | How many backups to keep at the target. Older ones are deleted after each backup that works. |
| `SPAWNBOX_BACKUP_PASSPHRASE_FILE` | `/etc/spawnbox/backup.passphrase` | The passphrase |
| `SPAWNBOX_BACKUP_METRICS_FILE` | None | A node exporter textfile. After each backup that works, the script writes `spawnbox_backup_last_success_timestamp_seconds` to it, for the `SpawnboxBackupMissing` alert. |

The script reads `--data-dir`, `--database-url`, `--database-ca-file` and
`--secrets-key-file` from `SPAWNBOX_ARGS` in `/etc/spawnbox/spawnbox.env`.
A backup to a local directory does not help if you lose the host's disk.
Use S3, or copy the directory to another place.

The server can run during a backup. A Postgres backup needs `pg_dump` of
the server's major version or newer; `install.sh` installs
`postgresql-client` when `--database-url` is set.

```sh
sudo systemctl start spawnbox-backup         # make a backup now
sudo journalctl -u spawnbox-backup           # see the result
sudo /opt/spawnbox/backup.sh --list          # list the backups
systemctl list-timers spawnbox-backup.timer  # see when the next one runs
```

### Restore a backup

1. Install Spawnbox on the host with the same flags as before, for
   example the same `--database-url`. The new server makes an empty
   database and a new `secrets.key`; the restore replaces them.
2. Put the passphrase in `/etc/spawnbox/backup.passphrase` (mode `0600`).
   If the backups are in S3, set `SPAWNBOX_BACKUP_TARGET` in
   `/etc/spawnbox/backup.env`.
3. Stop the server. With Postgres, stop every primary that shares the
   database, standbys too, on every host. A standby that still runs takes
   the lease and writes to the database while it is restored.

   ```sh
   sudo systemctl stop spawnbox
   ```

   With Postgres, the script refuses to restore while a primary holds the
   leader lease. The lease ends 15 seconds after its primary stops.
   `--ignore-lease` skips this check; use it only when you know that no
   primary runs, for example when the lease is left by a host that is gone.

4. Restore the newest backup, or a file or URL:

   ```sh
   sudo /opt/spawnbox/backup.sh --restore latest --force
   sudo /opt/spawnbox/backup.sh --restore s3://my-bucket/spawnbox/spawnbox-20260101T030000Z.tar.gpg --force
   ```

   The script decrypts and checks the whole backup before it changes
   anything. Without `--force`, it does not replace a SQLite database,
   a Postgres database that has tables, or files that are different. With
   `--force`, it keeps the old files as `<file>.pre-restore`. In Postgres,
   it drops the database user's current schema (usually `public`), with
   every table in it, makes it again and restores into it, all in one
   transaction: if a step fails, the database is as it was. The database
   user must own the schema. The Postgres database must exist.

5. The script then runs `spawn-api check-data`. It counts the tenants,
   keys, templates, secrets and sandboxes, and decrypts each secret, each
   sandbox env and each CA key with the restored `secrets.key`. It fails
   if one cannot be decrypted. You can run it yourself at any time:

   ```sh
   sudo /opt/spawnbox/bin/spawn-api check-data --data-dir /var/lib/spawnbox
   ```

   Add `--database-url` for Postgres. It changes nothing: it opens SQLite
   read-only and Postgres in read-only transactions, and does not upgrade
   the schema. It fails if the database's schema version is not the one
   this `spawn-api` writes; check with the binary that wrote the data, or
   start the matching server once to upgrade it.

6. Start the server, and check it:

   ```sh
   sudo systemctl start spawnbox
   spawnbox doctor
   ```

On a fleet, restore only the primary. The workers connect to it again,
because the fleet CA is the same. Sandboxes and nodes that changed after
the backup was made are as they were at the backup. Check
`GET /v1/nodes` and the events after the restore.

