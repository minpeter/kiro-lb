#define _POSIX_C_SOURCE 200809L
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sqlite3.h>

void *kiro_sql_open(const uint8_t *path, size_t path_len) {
    if (path == NULL || path_len == 0) {
        return NULL;
    }
    char *path_z = (char *)malloc(path_len + 1);
    if (path_z == NULL) {
        return NULL;
    }
    memcpy(path_z, path, path_len);
    path_z[path_len] = '\0';

    sqlite3 *db = NULL;
    int flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX;
    int rc = sqlite3_open_v2(path_z, &db, flags, NULL);
    free(path_z);
    if (rc != SQLITE_OK) {
        if (db != NULL) {
            sqlite3_close(db);
        }
        return NULL;
    }
    sqlite3_busy_timeout(db, 5000);
    return (void *)db;
}

int32_t kiro_sql_chmod600(const uint8_t *path, size_t path_len) {
    if (path == NULL || path_len == 0) {
        return -1;
    }
    char *path_z = (char *)malloc(path_len + 1);
    if (path_z == NULL) {
        return -1;
    }
    memcpy(path_z, path, path_len);
    path_z[path_len] = '\0';
    int rc = chmod(path_z, 0600);
    free(path_z);
    return rc == 0 ? 0 : -1;
}

int32_t kiro_sql_close(void *db_ptr) {
    if (db_ptr == NULL) {
        return 0;
    }
    return sqlite3_close_v2((sqlite3 *)db_ptr);
}

int32_t kiro_sql_exec(void *db_ptr, const uint8_t *sql, size_t sql_len) {
    if (db_ptr == NULL || sql == NULL) {
        return SQLITE_MISUSE;
    }
    char *sql_z = (char *)malloc(sql_len + 1);
    if (sql_z == NULL) {
        return SQLITE_NOMEM;
    }
    memcpy(sql_z, sql, sql_len);
    sql_z[sql_len] = '\0';
    char *errmsg = NULL;
    int rc = sqlite3_exec((sqlite3 *)db_ptr, sql_z, NULL, NULL, &errmsg);
    if (errmsg != NULL) {
        sqlite3_free(errmsg);
    }
    free(sql_z);
    return rc;
}

void *kiro_sql_prepare(void *db_ptr, const uint8_t *sql, size_t sql_len, int32_t *rc_out) {
    if (db_ptr == NULL || sql == NULL) {
        if (rc_out != NULL) *rc_out = SQLITE_MISUSE;
        return NULL;
    }
    sqlite3_stmt *stmt = NULL;
    int rc = sqlite3_prepare_v2((sqlite3 *)db_ptr, (const char *)sql, (int)sql_len, &stmt, NULL);
    if (rc_out != NULL) {
        *rc_out = rc;
    }
    if (rc != SQLITE_OK) {
        return NULL;
    }
    return (void *)stmt;
}

int32_t kiro_sql_finalize(void *stmt_ptr) {
    if (stmt_ptr == NULL) {
        return SQLITE_OK;
    }
    return sqlite3_finalize((sqlite3_stmt *)stmt_ptr);
}

int32_t kiro_sql_bind_null(void *stmt_ptr, int32_t idx) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    return sqlite3_bind_null((sqlite3_stmt *)stmt_ptr, idx);
}

int32_t kiro_sql_bind_i64(void *stmt_ptr, int32_t idx, int64_t val) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    return sqlite3_bind_int64((sqlite3_stmt *)stmt_ptr, idx, (sqlite3_int64)val);
}

int32_t kiro_sql_bind_f64(void *stmt_ptr, int32_t idx, double val) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    return sqlite3_bind_double((sqlite3_stmt *)stmt_ptr, idx, val);
}

int32_t kiro_sql_bind_text(void *stmt_ptr, int32_t idx, const uint8_t *data, size_t len) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    static const char empty = 0;
    const char *p = (data == NULL) ? &empty : (const char *)data;
    return sqlite3_bind_text((sqlite3_stmt *)stmt_ptr, idx, p, (int)len, SQLITE_TRANSIENT);
}

int32_t kiro_sql_bind_blob(void *stmt_ptr, int32_t idx, const uint8_t *data, size_t len) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    static const uint8_t empty = 0;
    const void *p = (data == NULL) ? &empty : (const void *)data;
    return sqlite3_bind_blob((sqlite3_stmt *)stmt_ptr, idx, p, (int)len, SQLITE_TRANSIENT);
}

/* Returns SQLITE_ROW (100), SQLITE_DONE (101), or error code. */
int32_t kiro_sql_step(void *stmt_ptr) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    return sqlite3_step((sqlite3_stmt *)stmt_ptr);
}

int32_t kiro_sql_reset(void *stmt_ptr) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    return sqlite3_reset((sqlite3_stmt *)stmt_ptr);
}

int32_t kiro_sql_clear_bindings(void *stmt_ptr) {
    if (stmt_ptr == NULL) return SQLITE_MISUSE;
    return sqlite3_clear_bindings((sqlite3_stmt *)stmt_ptr);
}

int32_t kiro_sql_col_count(void *stmt_ptr) {
    if (stmt_ptr == NULL) return 0;
    return sqlite3_column_count((sqlite3_stmt *)stmt_ptr);
}

/* 1=INT, 2=FLOAT, 3=TEXT, 4=BLOB, 5=NULL */
int32_t kiro_sql_col_type(void *stmt_ptr, int32_t col) {
    if (stmt_ptr == NULL) return SQLITE_NULL;
    return sqlite3_column_type((sqlite3_stmt *)stmt_ptr, col);
}

int64_t kiro_sql_col_i64(void *stmt_ptr, int32_t col) {
    if (stmt_ptr == NULL) return 0;
    return (int64_t)sqlite3_column_int64((sqlite3_stmt *)stmt_ptr, col);
}

double kiro_sql_col_f64(void *stmt_ptr, int32_t col) {
    if (stmt_ptr == NULL) return 0.0;
    return sqlite3_column_double((sqlite3_stmt *)stmt_ptr, col);
}

/* Copies up to out_cap bytes into out, returns full byte length (may exceed out_cap). */
size_t kiro_sql_col_text(void *stmt_ptr, int32_t col, uint8_t *out, size_t out_cap) {
    if (stmt_ptr == NULL) return 0;
    const unsigned char *text = sqlite3_column_text((sqlite3_stmt *)stmt_ptr, col);
    int n = sqlite3_column_bytes((sqlite3_stmt *)stmt_ptr, col);
    if (text == NULL || n <= 0) return 0;
    size_t len = (size_t)n;
    if (out != NULL && out_cap > 0) {
        size_t copy = len < out_cap ? len : out_cap;
        memcpy(out, text, copy);
    }
    return len;
}

size_t kiro_sql_col_blob(void *stmt_ptr, int32_t col, uint8_t *out, size_t out_cap) {
    if (stmt_ptr == NULL) return 0;
    const void *blob = sqlite3_column_blob((sqlite3_stmt *)stmt_ptr, col);
    int n = sqlite3_column_bytes((sqlite3_stmt *)stmt_ptr, col);
    if (blob == NULL || n <= 0) return 0;
    size_t len = (size_t)n;
    if (out != NULL && out_cap > 0) {
        size_t copy = len < out_cap ? len : out_cap;
        memcpy(out, blob, copy);
    }
    return len;
}

int64_t kiro_sql_changes(void *db_ptr) {
    if (db_ptr == NULL) return 0;
    return (int64_t)sqlite3_changes((sqlite3 *)db_ptr);
}

size_t kiro_sql_errmsg(void *db_ptr, uint8_t *out, size_t out_cap) {
    if (db_ptr == NULL) return 0;
    const char *msg = sqlite3_errmsg((sqlite3 *)db_ptr);
    if (msg == NULL) return 0;
    size_t len = strlen(msg);
    if (out != NULL && out_cap > 0) {
        size_t copy = len < out_cap ? len : out_cap;
        memcpy(out, msg, copy);
    }
    return len;
}
