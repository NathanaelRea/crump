# ADR 0033: History objects and SQLite metadata

Status: Accepted

Supersedes the storage portion of [ADR 0009](0009-persistent-project-history.md). Its append-only history, restore, and Git decisions remain in force.

Crump stores exact source and media bytes as immutable SHA-256 objects. Revision trees reference those objects, so unchanged files and repeated revisions share storage. Crump derives change summaries and diffs as needed.

A bundled SQLite database in rollback-journal mode (not WAL; the store is exclusively locked, and WAL's open/close file churn would trigger the workspace watcher) stores tree manifests, entries, and the Active pointer. Publication persists and syncs objects first, then commits the tree, entry, and Active pointer in one database transaction. Objects left behind by an interrupted publication can be collected under the store lock. A pending restore or source-edit journal references before and after objects and uses committed Active to recover the working files.

History is local and ignored by Git through the store's own `.gitignore`. The default directory is `.crump/`. An absolute `CRUMP_HISTORY_DIR` can point to a dedicated store for the Project; that store is bound to the first Project root that opens it and rejects any other. The legacy storage layout requires deletion before use.
