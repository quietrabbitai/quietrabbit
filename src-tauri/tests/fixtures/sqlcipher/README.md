# Cross-version SQLCipher fixtures (items.id=885)

Databases written by SQLCipher builds older than the pin, which the pinned build
must still open. `tests/sqlcipher_linkage.rs` reads them, always on a copy.

All content is synthetic. The key is public and for these files only:
`x'0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'`.

Each is a pair: the database (row one) and its `-wal` file (row two, never
checkpointed). The `-shm` file is not committed.

These files are databases, committed on purpose: synthetic test data under a
public key. Their `.bin` names fall outside both `.gitignore`'s database patterns
and the push content guard's database-file check (`.db`, `.sqlite`, `.sqlite3`),
so neither one stops them. Never use these names for a database that holds real
data.

| File | Written by | SHA-256 of the database | SHA-256 of the -wal |
|---|---|---|---|
| `written_by_4_14_0.bin` | SQLCipher 4.14.0 (SQLite 3.51.3), commit 778ab890, `build_sqlcipher.sh --shared` | `789616e5dcb778058820f2798ff281648b5181ebf3b78480c11e27a54f12b81b` | `6c475a6d671ed733b18b0176001a2c71b9bfa39d4f572bbcd975b5b89d9e420e` |
| `written_by_4_18_0.bin` | SQLCipher 4.18.0 (SQLite 3.53.4), Arch package 4.18.0-2 | `13ea92b92bd154bbe97e9bce26a66f9a2aefc8046a45cf9a4d82c8d753f6e663` | `ad2526e05a1dd9862db49397a2290525852dd10a99efcf5a708b626ea9bb0a87` |

Generated 2026-12-07 on x86-64 Linux with `write_fixture.c`, run inside an empty
directory so that no path is given to it:

    cc -DSQLITE_HAS_CODEC -I<prefix>/include -o writer write_fixture.c <prefix>/lib/libsqlite3.so -Wl,-rpath,<prefix>/lib
    writer written_by_4_14_0.bin 4.14.0

For the system's library, take the flags from `pkg-config --cflags --libs
sqlcipher`. The writer refuses a library of another version.

These are records of what those versions wrote. Do not regenerate them with a
newer library; add a pair for a new version instead.
