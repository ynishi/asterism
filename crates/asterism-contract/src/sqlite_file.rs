//! What a SQLite file states about itself, read without SQLite.
//!
//! Two crates open a database somebody else wrote: the importer SDK's
//! `SqliteScanner`, and the reader in `asterism-infra` that goes back to
//! a `.db` locator for its text. Both have to refuse the same files, and
//! this crate is the only one of Asterism's the SDK depends on, so the
//! rule is here, on the terms [`digest`](crate::digest) is.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// The page sizes of a database and its `-wal` file, when both state
/// one and they differ.
///
/// SQLite before 3.54.0 can return uninitialized page-cache memory as
/// row data for such a pair (RUSTSEC-2026-0459, CVE-2026-119375). The
/// version this workspace links has the fix; the check stays because it
/// says what is wrong with the file, and because the SDK is built into
/// importers whose SQLite this workspace does not choose. SQLite never
/// writes such a pair: the page size cannot change while a database is
/// in WAL mode.
///
/// `None` is "nothing to refuse" and never "this is a good database".
/// A file that is missing, unreadable, too short or not in SQLite's
/// format is left for SQLite to answer, which already says whose fault
/// each of those is.
///
/// A check on files at rest. Somebody replacing either one between this
/// and the open is not stopped.
///
/// The `-wal` is read first, and the database only when there is one.
/// On Unix, closing any handle on a file drops every POSIX lock this
/// process holds on it, SQLite's included, so the database is not
/// opened here without a reason to. The `-wal` carries no locks.
pub fn wal_page_size_mismatch(db_path: &Path) -> Option<(u32, u32)> {
    // SQLite resolves symlinks before it appends the suffix, so the
    // `-wal` it opens is the one beside the target.
    let real = std::fs::canonicalize(db_path).ok()?;
    let mut wal_path = real.clone().into_os_string();
    wal_path.push("-wal");

    let wal = wal_page_size(&read_prefix::<12>(Path::new(&wal_path))?)?;
    let db = db_page_size(&read_prefix::<18>(&real)?)?;
    (db != wal).then_some((db, wal))
}

/// The first `N` bytes of a file, or `None` if they cannot be had.
fn read_prefix<const N: usize>(path: &Path) -> Option<[u8; N]> {
    let mut buf = [0u8; N];
    File::open(path).ok()?.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The page size a database header states: big-endian at offset 16,
/// where 1 stands for 65536, which two bytes cannot hold.
fn db_page_size(header: &[u8; 18]) -> Option<u32> {
    if !header.starts_with(b"SQLite format 3\0") {
        return None;
    }
    match u16::from_be_bytes([header[16], header[17]]) {
        1 => Some(65_536),
        n => Some(u32::from(n)),
    }
}

/// The page size a `-wal` header states: big-endian at offset 8, after
/// a magic number whose last bit says how the checksums are ordered.
fn wal_page_size(header: &[u8; 12]) -> Option<u32> {
    let word = |at: usize| {
        u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    (word(0) & !1 == 0x377f_0682).then(|| word(8))
}
