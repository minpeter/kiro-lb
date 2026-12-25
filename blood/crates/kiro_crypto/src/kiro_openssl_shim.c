#define _POSIX_C_SOURCE 200809L
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/types.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <netdb.h>
#include <arpa/inet.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>

#include <openssl/crypto.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/hmac.h>
#include <openssl/rand.h>
#include <openssl/sha.h>
#include <openssl/ssl.h>
#include <openssl/x509v3.h>

/* Returns 0 on success, -1 on failure. out must be >= 32 bytes. */
int32_t kiro_sha256(const uint8_t *data, size_t data_len, uint8_t *out, size_t out_len) {
    if (out == NULL || out_len < 32) {
        return -1;
    }
    static const uint8_t empty = 0;
    const uint8_t *in = (data == NULL) ? &empty : data;
    unsigned int md_len = 0;
    if (EVP_Digest(in, data_len, out, &md_len, EVP_sha256(), NULL) != 1 || md_len != 32) {
        return -1;
    }
    return 0;
}

/* Returns 0 on success, -1 on failure. out must be >= 32 bytes. */
int32_t kiro_hmac_sha256(
    const uint8_t *key, size_t key_len,
    const uint8_t *data, size_t data_len,
    uint8_t *out, size_t out_len
) {
    if (out == NULL || out_len < 32) {
        return -1;
    }
    static const uint8_t empty = 0;
    const uint8_t *k = (key == NULL) ? &empty : key;
    const uint8_t *d = (data == NULL) ? &empty : data;
    unsigned int md_len = 0;
    if (HMAC(EVP_sha256(), k, (int)key_len, d, data_len, out, &md_len) == NULL || md_len != 32) {
        return -1;
    }
    return 0;
}

/* OpenSSL EVP_PBE_scrypt matching Rust scrypt(N=16384, r=8, p=1, dkLen=32). */
int32_t kiro_scrypt(
    const uint8_t *pass, size_t pass_len,
    const uint8_t *salt, size_t salt_len,
    uint64_t n, uint64_t r, uint64_t p,
    uint8_t *out, size_t out_len
) {
    if (out == NULL || out_len == 0) {
        return -1;
    }
    static const uint8_t empty = 0;
    const char *pw = (pass == NULL) ? (const char *)&empty : (const char *)pass;
    const unsigned char *sl = (salt == NULL) ? &empty : salt;
    /* Allow up to 64 MiB memory for N=16384, r=8, p=1 (~16 MiB needed). */
    uint64_t maxmem = 64ULL * 1024ULL * 1024ULL;
    if (EVP_PBE_scrypt(pw, pass_len, sl, salt_len, n, r, p, maxmem, out, out_len) != 1) {
        return -1;
    }
    return 0;
}

/* Cryptographically secure random bytes via OpenSSL RAND_bytes. */
int32_t kiro_rand_bytes(uint8_t *out, size_t out_len) {
    if (out == NULL && out_len > 0) {
        return -1;
    }
    if (out_len == 0) {
        return 0;
    }
    if (RAND_bytes(out, (int)out_len) != 1) {
        return -1;
    }
    return 0;
}

/* Constant-time byte slice equality via CRYPTO_memcmp. Returns 1 if equal, 0 otherwise. */
int32_t kiro_ct_eq(const uint8_t *a, size_t a_len, const uint8_t *b, size_t b_len) {
    if (a_len != b_len) {
        return 0;
    }
    if (a_len == 0) {
        return 1;
    }
    if (a == NULL || b == NULL) {
        return 0;
    }
    return CRYPTO_memcmp(a, b, a_len) == 0 ? 1 : 0;
}

/* ---------- OpenSSL TLS 1.2/1.3 client transport ---------- */

typedef struct {
    SSL_CTX *ctx;
} KiroTlsCtx;

typedef struct {
    SSL *ssl;
} KiroTlsConn;

void *kiro_tls_ctx_new(int32_t alpn_h2) {
    SSL_CTX *ctx = SSL_CTX_new(TLS_client_method());
    if (ctx == NULL) {
        return NULL;
    }
    if (SSL_CTX_set_min_proto_version(ctx, TLS1_2_VERSION) != 1) {
        SSL_CTX_free(ctx);
        return NULL;
    }
    if (SSL_CTX_set_default_verify_paths(ctx) != 1) {
        SSL_CTX_free(ctx);
        return NULL;
    }
    SSL_CTX_set_verify(ctx, SSL_VERIFY_PEER, NULL);
    /* Mirror Kiro CLI HTTP/1.1 transport: NEVER negotiate ALPN `h2` while the
     * Blood HTTP client writes HTTP/1.1 bytes, even when `alpn_h2 != 0`
     * (`UPSTREAM_HTTP2=true`). Keep the signature intact and leave ALPN unset. */
    (void)alpn_h2;
    KiroTlsCtx *wrap = (KiroTlsCtx *)malloc(sizeof(KiroTlsCtx));
    if (wrap == NULL) {
        SSL_CTX_free(ctx);
        return NULL;
    }
    wrap->ctx = ctx;
    return (void *)wrap;
}

void kiro_tls_ctx_free(void *ctx_ptr) {
    if (ctx_ptr == NULL) {
        return;
    }
    KiroTlsCtx *wrap = (KiroTlsCtx *)ctx_ptr;
    if (wrap->ctx != NULL) {
        SSL_CTX_free(wrap->ctx);
    }
    free(wrap);
}

void *kiro_tls_connect_fd(void *ctx_ptr, int32_t fd, const uint8_t *host, size_t host_len) {
    if (ctx_ptr == NULL || fd < 0 || host == NULL || host_len == 0 || host_len > 255) {
        return NULL;
    }
    KiroTlsCtx *wrap = (KiroTlsCtx *)ctx_ptr;
    char host_z[256];
    memcpy(host_z, host, host_len);
    host_z[host_len] = '\0';

    SSL *ssl = SSL_new(wrap->ctx);
    if (ssl == NULL) {
        return NULL;
    }
    /* Strip optional IPv6 brackets for IP-literal detection (RFC 6066 §3). */
    const char *ip_cand = host_z;
    char ip_unbracketed[256];
    if (host_len >= 2 && host_z[0] == '[' && host_z[host_len - 1] == ']') {
        memcpy(ip_unbracketed, host_z + 1, host_len - 2);
        ip_unbracketed[host_len - 2] = '\0';
        ip_cand = ip_unbracketed;
    }
    struct in_addr v4_tmp;
    struct in6_addr v6_tmp;
    int is_ip_literal = (inet_pton(AF_INET, ip_cand, &v4_tmp) == 1) ||
                        (inet_pton(AF_INET6, ip_cand, &v6_tmp) == 1);

    X509_VERIFY_PARAM *param = SSL_get0_param(ssl);
    if (param == NULL) {
        SSL_free(ssl);
        return NULL;
    }
    if (is_ip_literal) {
        /* RFC 6066 forbids IP literals in TLS SNI; verify against IP SAN instead. */
        if (X509_VERIFY_PARAM_set1_ip_asc(param, ip_cand) != 1) {
            SSL_free(ssl);
            return NULL;
        }
    } else {
        if (SSL_set_tlsext_host_name(ssl, host_z) != 1) {
            SSL_free(ssl);
            return NULL;
        }
        X509_VERIFY_PARAM_set_hostflags(param, X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS);
        if (X509_VERIFY_PARAM_set1_host(param, host_z, host_len) != 1) {
            SSL_free(ssl);
            return NULL;
        }
    }
    if (SSL_set_fd(ssl, fd) != 1) {
        SSL_free(ssl);
        return NULL;
    }
    int rc = SSL_connect(ssl);
    if (rc != 1) {
        SSL_free(ssl);
        return NULL;
    }
    if (SSL_get_verify_result(ssl) != X509_V_OK) {
        SSL_shutdown(ssl);
        SSL_free(ssl);
        return NULL;
    }
    KiroTlsConn *conn = (KiroTlsConn *)malloc(sizeof(KiroTlsConn));
    if (conn == NULL) {
        SSL_shutdown(ssl);
        SSL_free(ssl);
        return NULL;
    }
    conn->ssl = ssl;
    return (void *)conn;
}

/* Returns >0 bytes read, 0 on clean EOF, -2 on WANT_READ/WANT_WRITE, -1 on error. */
int64_t kiro_tls_read(void *conn_ptr, uint8_t *buf, size_t buf_len) {
    if (conn_ptr == NULL || buf == NULL) {
        return -1;
    }
    if (buf_len == 0) {
        return 0;
    }
    KiroTlsConn *conn = (KiroTlsConn *)conn_ptr;
    int cap = (buf_len > 65536) ? 65536 : (int)buf_len;
    int n = SSL_read(conn->ssl, buf, cap);
    if (n > 0) {
        return (int64_t)n;
    }
    int err = SSL_get_error(conn->ssl, n);
    if (err == SSL_ERROR_ZERO_RETURN) {
        return 0;
    }
    if (err == SSL_ERROR_WANT_READ || err == SSL_ERROR_WANT_WRITE) {
        return -2;
    }
    if (err == SSL_ERROR_SYSCALL && n == 0 && errno == 0) {
        return 0;
    }
    return -1;
}

/* Returns >0 bytes written, -2 on WANT_READ/WANT_WRITE, -1 on error. */
int64_t kiro_tls_write(void *conn_ptr, const uint8_t *buf, size_t buf_len) {
    if (conn_ptr == NULL) {
        return -1;
    }
    if (buf_len == 0) {
        return 0;
    }
    if (buf == NULL) {
        return -1;
    }
    KiroTlsConn *conn = (KiroTlsConn *)conn_ptr;
    int cap = (buf_len > 65536) ? 65536 : (int)buf_len;
    int n = SSL_write(conn->ssl, buf, cap);
    if (n > 0) {
        return (int64_t)n;
    }
    int err = SSL_get_error(conn->ssl, n);
    if (err == SSL_ERROR_WANT_READ || err == SSL_ERROR_WANT_WRITE) {
        return -2;
    }
    return -1;
}

/* Returns negotiated ALPN: 0=none, 1=http/1.1, 2=h2. */
int32_t kiro_tls_alpn(void *conn_ptr) {
    if (conn_ptr == NULL) {
        return 0;
    }
    KiroTlsConn *conn = (KiroTlsConn *)conn_ptr;
    const unsigned char *data = NULL;
    unsigned int len = 0;
    SSL_get0_alpn_selected(conn->ssl, &data, &len);
    if (data == NULL || len == 0) {
        return 0;
    }
    if (len == 2 && memcmp(data, "h2", 2) == 0) {
        return 2;
    }
    if (len == 8 && memcmp(data, "http/1.1", 8) == 0) {
        return 1;
    }
    return 0;
}

void kiro_tls_close(void *conn_ptr) {
    if (conn_ptr == NULL) {
        return;
    }
    KiroTlsConn *conn = (KiroTlsConn *)conn_ptr;
    if (conn->ssl != NULL) {
        SSL_shutdown(conn->ssl);
        SSL_free(conn->ssl);
    }
    free(conn);
}

/* ---------- POSIX TCP client transport for upstream HTTP/1.1 + OpenSSL TLS ---------- */

int32_t kiro_tcp_connect(const uint8_t *host, size_t host_len, uint16_t port, int32_t timeout_ms) {
    if (host == NULL || host_len == 0 || host_len > 255) {
        return -1;
    }
    char host_z[256];
    memcpy(host_z, host, host_len);
    host_z[host_len] = '\0';
    char port_z[16];
    snprintf(port_z, sizeof(port_z), "%u", (unsigned)port);

    struct addrinfo hints;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;

    struct addrinfo *res = NULL;
    if (getaddrinfo(host_z, port_z, &hints, &res) != 0 || res == NULL) {
        return -1;
    }

    int fd = -1;
    for (struct addrinfo *ai = res; ai != NULL; ai = ai->ai_next) {
        int s = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
        if (s < 0) continue;

        int flags = fcntl(s, F_GETFL, 0);
        if (flags >= 0 && timeout_ms > 0) {
            fcntl(s, F_SETFL, flags | O_NONBLOCK);
        }
        int rc = connect(s, ai->ai_addr, ai->ai_addrlen);
        if (rc < 0 && errno == EINPROGRESS && timeout_ms > 0) {
            struct pollfd pfd;
            pfd.fd = s;
            pfd.events = POLLOUT;
            pfd.revents = 0;
            int pr = poll(&pfd, 1, timeout_ms);
            if (pr > 0) {
                int err = 0;
                socklen_t elen = sizeof(err);
                if (getsockopt(s, SOL_SOCKET, SO_ERROR, &err, &elen) == 0 && err == 0) {
                    rc = 0;
                }
            }
        }
        if (rc == 0) {
            if (flags >= 0) {
                fcntl(s, F_SETFL, flags & ~O_NONBLOCK);
            }
            int one = 1;
            setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
            setsockopt(s, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof(one));
#ifdef TCP_KEEPIDLE
            int keepidle = 30;
            setsockopt(s, IPPROTO_TCP, TCP_KEEPIDLE, &keepidle, sizeof(keepidle));
#elif defined(TCP_KEEPALIVE)
            int keepidle = 30;
            setsockopt(s, IPPROTO_TCP, TCP_KEEPALIVE, &keepidle, sizeof(keepidle));
#endif
#ifdef TCP_KEEPINTVL
            int keepintvl = 10;
            setsockopt(s, IPPROTO_TCP, TCP_KEEPINTVL, &keepintvl, sizeof(keepintvl));
#endif
#ifdef TCP_KEEPCNT
            int keepcnt = 3;
            setsockopt(s, IPPROTO_TCP, TCP_KEEPCNT, &keepcnt, sizeof(keepcnt));
#endif
            if (timeout_ms > 0) {
                struct timeval tv;
                tv.tv_sec = timeout_ms / 1000;
                tv.tv_usec = (timeout_ms % 1000) * 1000;
                setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
                setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
            }
            fd = s;
            break;
        }
        close(s);
    }
    freeaddrinfo(res);
    return (int32_t)fd;
}

int32_t kiro_tcp_set_timeout(int32_t fd, int32_t timeout_ms) {
    if (fd < 0 || timeout_ms < 0) return -1;
    struct timeval tv;
    tv.tv_sec = timeout_ms / 1000;
    tv.tv_usec = (timeout_ms % 1000) * 1000;
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) != 0) return -1;
    if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv)) != 0) return -1;
    return 0;
}

int64_t kiro_tcp_read(int32_t fd, uint8_t *buf, size_t buf_len) {
    if (fd < 0 || buf == NULL) return -1;
    if (buf_len == 0) return 0;
    ssize_t n;
    do {
        n = recv(fd, buf, buf_len > 65536 ? 65536 : buf_len, 0);
    } while (n < 0 && errno == EINTR);
    if (n < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -2;
        return -1;
    }
    return (int64_t)n;
}

int64_t kiro_tcp_write(int32_t fd, const uint8_t *buf, size_t buf_len) {
    if (fd < 0) return -1;
    if (buf_len == 0) return 0;
    if (buf == NULL) return -1;
    int flags = 0;
#ifdef MSG_NOSIGNAL
    flags = MSG_NOSIGNAL;
#endif
    ssize_t n;
    do {
        n = send(fd, buf, buf_len > 65536 ? 65536 : buf_len, flags);
    } while (n < 0 && errno == EINTR);
    if (n < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -2;
        return -1;
    }
    return (int64_t)n;
}

void kiro_tcp_close(int32_t fd) {
    if (fd >= 0) {
        close(fd);
    }
}
