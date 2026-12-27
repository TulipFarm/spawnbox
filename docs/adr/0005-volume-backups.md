# ADR-0005: Volume Backups Are Sealed Copies in the Build Store

## Context

The data of a volume is one file on one host. If the host is lost, the data is lost. The database backup (ADR-0004) has only the records of volumes. A backup must not be accepted if it is cut short, changed or belongs to another tenant, and a failed restore must not damage a good volume.

## Decision

1. **The build store holds the backups (`crates/spawn-api/src/store.rs`)**:
   - Each backup is one object at `<prefix>/backups/<id>`. Operators set one object store, not two.
   - The primary relays the data between the store and the host that has the volume. Workers need no access to the store.
2. **Backups are sealed (`crates/spawn-api/src/fleet/backups.rs`)**:
   - Each backup has its own random data key. The key is sealed with `secrets.key` under a label with the tenant and the backup ID.
   - The data is sealed in chunks of up to 1 MiB. The label of each chunk has the backup ID, the position and a mark on the last chunk, so a missing, moved, changed or foreign chunk does not open.
3. **A backup is a copy at one moment (`crates/spawn-api/src/db.rs`)**:
   - A running or paused writer blocks a backup, and a backup blocks new writers. The check and the lock are one database transaction.
   - A copy under a live writer was not chosen: it needs a file system freeze in the guest, which works differently on Firecracker and gVisor.
4. **A restore replaces the file only at the end**:
   - The host writes a new file, and renames it over the old one only after each chunk opened. The content of a volume is always all old or all restored.
   - A volume in the state `restoring` or `failed` cannot be mounted, so a new volume never appears as an empty disk.
5. **A restart ends unfinished work**:
   - At the start, the primary marks unfinished backups and restores as failed. It deletes the objects of only the backups in its own database, because other servers can use the same store.

## Consequences

- A lost host no longer means lost volumes, if a backup exists. Backups are made only on request, so the client owns the schedule and the retention.
- A backup cannot be read without the `secrets.key` that sealed it.
- A volume with a writer that always runs cannot be backed up until that sandbox stops or becomes `cold`.
- All backup traffic goes through the primary. At most 4 backups and restores run at the same time.
