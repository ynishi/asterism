# asterism-contract::sqlite_file

What a SQLite file states about itself, read without SQLite.

Two crates open a database somebody else wrote: the importer SDK's
`SqliteScanner`, and the reader in `asterism-infra` that goes back to
a `.db` locator for its text. Both have to refuse the same files, and
this crate is the only one of Asterism's the SDK depends on, so the
rule is here, on the terms [`digest`](crate::digest) is.

## Functions

- `wal_page_size_mismatch` — The page sizes of a database and its `-wal` file, when both state

