/*
 * A C program on musl that runs SQLite on a database in memory, linked into a
 * Scarlet unikernel. It exits with the number of failed checks.
 */
#include <sqlite3.h>
#include <stdio.h>
#include <string.h>

static int failures;

static void check(const char *name, int ok) {
    failures += !ok;
    printf("%s %s\n", ok ? "ok  " : "FAIL", name);
}

/* The first column of the first row of `sql`, or -1. */
static long long query_integer(sqlite3 *db, const char *sql) {
    sqlite3_stmt *statement;
    long long value = -1;
    if (sqlite3_prepare_v2(db, sql, -1, &statement, 0) != SQLITE_OK) {
        printf("%s: %s\n", sql, sqlite3_errmsg(db));
        return -1;
    }
    if (sqlite3_step(statement) == SQLITE_ROW) {
        value = sqlite3_column_int64(statement, 0);
    }
    sqlite3_finalize(statement);
    return value;
}

/* The first column of every row of `sql`, joined with commas. */
static void query_text(sqlite3 *db, const char *sql, char *out, size_t size) {
    sqlite3_stmt *statement;
    out[0] = 0;
    if (sqlite3_prepare_v2(db, sql, -1, &statement, 0) != SQLITE_OK) {
        printf("%s: %s\n", sql, sqlite3_errmsg(db));
        return;
    }
    while (sqlite3_step(statement) == SQLITE_ROW) {
        size_t used = strlen(out);
        snprintf(out + used, size - used, "%s%s", used ? "," : "",
                 (const char *)sqlite3_column_text(statement, 0));
    }
    sqlite3_finalize(statement);
}

int main(void) {
    sqlite3 *db;
    char text[128];

    printf("SQLite %s on Scarlet\n", sqlite3_libversion());
    check("open a database in memory", sqlite3_open(":memory:", &db) == SQLITE_OK);
    check("create tables",
          sqlite3_exec(db,
                       "CREATE TABLE city(id INTEGER PRIMARY KEY, name TEXT, country TEXT);"
                       "CREATE TABLE reading(city INTEGER REFERENCES city, day INTEGER,"
                       "                     celsius REAL);"
                       "CREATE INDEX reading_city ON reading(city, day);"
                       "INSERT INTO city VALUES (1, 'Kyoto', 'JP'), (2, 'Osaka', 'JP'),"
                       "                        (3, 'Lyon', 'FR'), (4, 'Turin', 'IT');",
                       0, 0, 0) == SQLITE_OK);

    /* 4 cities x 500 days, bound to one prepared statement in a transaction. */
    sqlite3_stmt *insert;
    int inserted = sqlite3_exec(db, "BEGIN", 0, 0, 0) == SQLITE_OK &&
                   sqlite3_prepare_v2(db, "INSERT INTO reading VALUES (?, ?, ?)", -1, &insert,
                                      0) == SQLITE_OK;
    for (int city = 1; inserted && city <= 4; city++) {
        for (int day = 0; day < 500; day++) {
            sqlite3_bind_int(insert, 1, city);
            sqlite3_bind_int(insert, 2, day);
            sqlite3_bind_double(insert, 3, city * 5 + (day % 10) * 0.5);
            inserted &= sqlite3_step(insert) == SQLITE_DONE;
            sqlite3_reset(insert);
        }
    }
    sqlite3_finalize(insert);
    check("insert 2000 rows", inserted && sqlite3_exec(db, "COMMIT", 0, 0, 0) == SQLITE_OK);

    check("count", query_integer(db, "SELECT count(*) FROM reading") == 2000);
    check("aggregate over an index",
          query_integer(db, "SELECT sum(day) FROM reading WHERE city = 3 AND day < 100") == 4950);
    check("real arithmetic",
          query_integer(db, "SELECT CAST(avg(celsius) * 100 AS INTEGER) FROM reading"
                            " WHERE city = 2") == 1225);
    query_text(db,
               "SELECT name FROM city JOIN reading ON reading.city = city.id"
               " GROUP BY city.id HAVING max(celsius) > 12 ORDER BY name DESC",
               text, sizeof(text));
    check("join, group and order", strcmp(text, "Turin,Osaka,Lyon") == 0);
    query_text(db,
               "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x * 2 FROM n WHERE x < 64)"
               " SELECT group_concat(x, ' ') FROM n",
               text, sizeof(text));
    check("recursive query", strcmp(text, "1 2 4 8 16 32 64") == 0);
    query_text(db, "SELECT upper(substr(name, 1, 2)) || printf('%03d', id) FROM city"
                   " WHERE country = 'JP' ORDER BY id",
               text, sizeof(text));
    check("string functions", strcmp(text, "KY001,OS002") == 0);
    check("update and delete",
          sqlite3_exec(db,
                       "UPDATE reading SET celsius = celsius + 1 WHERE city = 1;"
                       "DELETE FROM reading WHERE day >= 250;",
                       0, 0, 0) == SQLITE_OK &&
              query_integer(db, "SELECT count(*) FROM reading") == 1000 &&
              query_integer(db, "SELECT CAST(min(celsius) AS INTEGER) FROM reading"
                                " WHERE city = 1") == 6);
    check("a constraint is enforced",
          sqlite3_exec(db, "INSERT INTO city VALUES (1, 'Nara', 'JP')", 0, 0, 0) ==
              SQLITE_CONSTRAINT);
    sqlite3 *file;
    int opened = sqlite3_open("/data.db", &file);
    sqlite3_close(file);
    check("a file cannot be opened", opened == SQLITE_CANTOPEN);
    query_text(db, "PRAGMA integrity_check", text, sizeof(text));
    check("integrity", strcmp(text, "ok") == 0);
    check("close", sqlite3_close(db) == SQLITE_OK);
    return failures;
}
