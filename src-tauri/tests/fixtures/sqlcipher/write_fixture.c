/* Writes one cross-version fixture (items.id=885). See README.md.
 *
 * usage: write_fixture <file name, in the current directory> <SQLCipher version>
 *
 * The content is synthetic and the key is a public test key. The process ends
 * without closing the database, so the last rows stay in the -wal file only.
 */
#include <sqlite3.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define TEST_KEY "\"x'0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\""

static char seen[128];

static int first_value(void *unused, int n, char **values, char **names) {
  (void)unused;
  (void)names;
  if (n >= 1 && values[0]) snprintf(seen, sizeof seen, "%s", values[0]);
  return 0;
}

static void run(sqlite3 *db, const char *sql) {
  char *message = 0;
  if (sqlite3_exec(db, sql, first_value, 0, &message) != SQLITE_OK) {
    fprintf(stderr, "write_fixture: %s: %s\n", sql, message ? message : "failed");
    exit(1);
  }
}

int main(int argc, char **argv) {
  sqlite3 *db;
  if (argc != 3 || access(argv[1], F_OK) == 0 ||
      sqlite3_open(argv[1], &db) != SQLITE_OK) {
    fprintf(stderr, "write_fixture: <new file> <SQLCipher version>\n");
    return 1;
  }
  /* The app's order: key, cipher_compatibility, journal_mode. */
  run(db, "PRAGMA key = " TEST_KEY);
  run(db, "PRAGMA cipher_compatibility = 4");
  run(db, "PRAGMA cipher_version");
  if (strncmp(seen, argv[2], strlen(argv[2])) != 0) {
    fprintf(stderr, "write_fixture: cipher_version '%s', expected %s\n", seen, argv[2]);
    return 1;
  }
  printf("write_fixture: SQLCipher %s, SQLite %s\n", seen, sqlite3_libversion());
  run(db, "PRAGMA journal_mode = WAL");
  run(db, "PRAGMA wal_autocheckpoint = 0");
  run(db, "CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT NOT NULL)");
  run(db, "CREATE VIRTUAL TABLE note_fts USING fts5(body)");
  run(db, "INSERT INTO note (id, body) VALUES (1, 'synthetic row one: checkpointed marmalade')");
  run(db, "INSERT INTO note_fts (rowid, body) SELECT id, body FROM note");
  run(db, "PRAGMA wal_checkpoint(TRUNCATE)");
  /* From here on, the -wal file only. */
  run(db, "INSERT INTO note (id, body) VALUES (2, 'synthetic row two: uncheckpointed gooseberry')");
  run(db, "INSERT INTO note_fts (rowid, body) SELECT id, body FROM note WHERE id = 2");
  fflush(stdout);
  _exit(0);
}
