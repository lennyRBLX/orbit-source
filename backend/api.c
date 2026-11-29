#include "catalog_archive.h"
#include "assets.h"
#include "orbit.h"
#include "remote_sources.h"
#include "catalog_view.h"
#include "packages.h"
#include "archive_account.h"
#include "viking_pass.h"
#include "ntfy.h"
#include "debrid.h"
#include "receive.h"
#include "zero_probe.h"
#include "zero_link.h"
#include "links.h"
#include "space.h"
#include "zero_companion.h"
#include "firmware.h"
#include "files.h"
#include "support.h"
#include "announcements.h"
#include "power.h"
#include "history.h"
#include "bundle.h"
#include <openssl/evp.h>
#include <openssl/crypto.h>
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <microhttpd.h>
#include <netinet/in.h>
#include <poll.h>
#include <zlib.h>
#include <openssl/crypto.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#ifdef ORBIT_TEST
#define ORBIT_PLATFORM "fixture"
#else
#define ORBIT_PLATFORM (orbit.desktop ? "desktop" : "ps5")
#endif
static struct MHD_Daemon *daemon_handle;
static pthread_t api_thread;
static atomic_bool api_stopping;
static bool api_thread_started;
static unsigned large_requests;
static atomic_int listener_receive_buffer;
typedef struct {
    unsigned char *body;
    size_t length, limit;
    bool too_large, large;
} Request;
/* Queues r with the headers every page and API response carries. */
static enum MHD_Result send_response(struct MHD_Connection *c, unsigned code, struct MHD_Response *r,
                                     const char *mime, const char *cache) {
    if (!r)
        return MHD_NO;
    MHD_add_response_header(r, "Content-Type", mime);
    MHD_add_response_header(r, "X-Content-Type-Options", "nosniff");
    MHD_add_response_header(r, "Referrer-Policy", "no-referrer");
    MHD_add_response_header(r, "Cache-Control", cache);
    MHD_add_response_header(r, "Content-Security-Policy",
                            "default-src 'self'; img-src 'self' https: blob:; style-src 'self' "
                            "'unsafe-inline'; script-src 'self'; "
                            "connect-src 'self'; frame-ancestors 'none'; base-uri 'none'");
    enum MHD_Result rc = MHD_queue_response(c, code, r);
    MHD_destroy_response(r);
    return rc;
}
/* Sends a malloc'd body without copying it, and frees it once sent. */
static enum MHD_Result respond_owned(struct MHD_Connection *c, unsigned code, void *body, size_t n,
                                     const char *mime) {
    struct MHD_Response *r = MHD_create_response_from_buffer_with_free_callback(n, body, free);
    if (!r) {
        free(body);
        return MHD_NO;
    }
    return send_response(c, code, r, mime, "no-store");
}
static enum MHD_Result json_response(struct MHD_Connection *c, unsigned code, cJSON *o) {
    char *s = cJSON_PrintUnformatted(o);
    cJSON_Delete(o);
    if (!s)
        return MHD_NO;
    return respond_owned(c, code, s, strlen(s), "application/json");
}
static enum MHD_Result error(struct MHD_Connection *c, unsigned code, const char *message) {
    cJSON *o = cJSON_CreateObject();
    cJSON_AddStringToObject(o, "error", message);
    return json_response(c, code, o);
}
/* A q-value above zero; a malformed one counts as a refusal. */
static bool quality_positive(const char *q, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (q[i] >= '1' && q[i] <= '9') return true;
        if (q[i] != '0' && q[i] != '.') return false;
    }
    return false;
}
/* Whether the client takes a gzip body: Accept-Encoding names gzip (or
 * x-gzip), or * without naming gzip, with a q-value above zero. Clients that
 * send none, like the TV app, get the plain body. */
static bool accepts_gzip(struct MHD_Connection *c) {
    const char *p = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Accept-Encoding");
    int gzip = -1, any = -1; /* Not named, refused (0) or accepted (1). */
    while (p && *p) {
        p += strspn(p, " \t,");
        size_t n = strcspn(p, " \t,;");
        if (!n) break;
        const bool named = (n == 4 && !strncasecmp(p, "gzip", 4)) || (n == 6 && !strncasecmp(p, "x-gzip", 6));
        const bool star = n == 1 && *p == '*';
        bool accepted = true;
        p += n;
        for (;;) {
            p += strspn(p, " \t");
            if (*p != ';') break;
            p++;
            p += strspn(p, " \t");
            size_t name = strcspn(p, " \t=;,");
            const bool quality = name == 1 && (*p == 'q' || *p == 'Q');
            p += name;
            p += strspn(p, " \t");
            if (*p != '=') continue;
            p++;
            p += strspn(p, " \t");
            size_t value = strcspn(p, " \t;,");
            if (quality) accepted = quality_positive(p, value);
            p += value;
        }
        p += strcspn(p, ",");
        if (named) gzip = accepted;
        else if (star) any = accepted;
    }
    return gzip == 1 || (gzip < 0 && any == 1);
}
/* A text file kept gzipped only, unpacked for a client that doesn't take gzip.
 * NULL when memory is short or the stored copy doesn't unpack to its size. */
static unsigned char *asset_unpacked(const struct orbit_asset *a) {
    unsigned char *out = malloc(a->size ? a->size : 1);
    z_stream z = {0};
    if (!out || inflateInit2(&z, 15 + 16) != Z_OK) {
        free(out);
        return NULL;
    }
    z.next_in = (unsigned char *)a->gzip;
    z.avail_in = (uInt)a->gzip_size;
    z.next_out = out;
    z.avail_out = (uInt)a->size;
    const int rc = inflate(&z, Z_FINISH);
    const bool whole = rc == Z_STREAM_END && z.total_out == a->size;
    inflateEnd(&z);
    if (!whole) {
        free(out);
        return NULL;
    }
    return out;
}
/* Serve bundled UI assets without copying. Only content-hashed filenames
 * qualify for immutable caching across payload updates. */
static enum MHD_Result asset_response(struct MHD_Connection *c, const struct orbit_asset *a) {
    const bool gzip = a->gzip && accepts_gzip(c);
    struct MHD_Response *r;
    if (gzip) r = MHD_create_response_from_buffer_static(a->gzip_size, a->gzip);
    else if (a->data) r = MHD_create_response_from_buffer_static(a->size, a->data);
    else {
        unsigned char *plain = asset_unpacked(a);
        if (!plain)
            return error(c, 503, "Orbit is short of memory. Try again shortly.");
        r = MHD_create_response_from_buffer_with_free_callback(a->size, plain, free);
        if (!r) free(plain);
    }
    if (!r)
        return MHD_NO;
    if (a->gzip) MHD_add_response_header(r, "Vary", "Accept-Encoding");
    if (gzip) MHD_add_response_header(r, "Content-Encoding", "gzip");
    return send_response(c, 200, r, a->mime,
                         a->immutable ? "public, max-age=31536000, immutable" : "no-store");
}
/* Built once and shared by every request until the catalogue, sources or
 * firmware change (backend/catalog_view.c); sent without a copy. */
static enum MHD_Result catalog_response(struct MHD_Connection *c, bool addons) {
    bool gzip = accepts_gzip(c);
    CatalogBody *body = catalog_view_get(addons, &gzip);
    if (!body)
        return error(c, 503, "Orbit is short of memory. Try again shortly.");
    struct MHD_Response *r = MHD_create_response_from_buffer_with_free_callback_cls(
        catalog_body_size(body), catalog_body_data(body), catalog_body_release, body);
    if (!r) {
        catalog_body_release(body);
        return MHD_NO;
    }
    MHD_add_response_header(r, "Vary", "Accept-Encoding");
    if (gzip) MHD_add_response_header(r, "Content-Encoding", "gzip");
    return send_response(c, 200, r, "application/json", "no-store");
}
/* Only literals and names in local-use namespaces. Accepting every hostname
 * would let an internet origin reach the console through DNS rebinding. No DNS
 * lookup (or user-controlled outbound request) is needed to validate a Host. */
static bool local_host(const char *host) {
    if (!host || !*host || strlen(host) > 260)
        return false;
    char h[261];
    copy_text(h, sizeof h, host);
    char *p = strchr(h, ':');
    if (p) {
        *p++ = 0;
        unsigned port = 0;
        if (!*p) return false;
        for (; *p; p++) {
            if (*p < '0' || *p > '9' || port > 6553) return false;
            port = port * 10 + (unsigned)(*p - '0');
        }
        if (port != (unsigned)orbit.port) return false;
    }
    size_t length = strlen(h);
    if (!length || length > 253) return false;
    if (h[length - 1] == '.') h[--length] = 0;
    if (!length) return false;
    size_t label = 0;
    for (size_t i = 0; i < length; i++) {
        char ch = h[i];
        if (ch >= 'A' && ch <= 'Z') h[i] = ch = (char)(ch - 'A' + 'a');
        if (ch == '.') {
            if (!label || h[i - 1] == '-') return false;
            label = 0;
        } else {
            if (!((ch >= 'a' && ch <= 'z') || (ch >= '0' && ch <= '9') || ch == '-') ||
                (!label && ch == '-') || ++label > 63) return false;
        }
    }
    if (!label || h[length - 1] == '-') return false;
    if (!strcmp(h, "localhost"))
        return true;
    struct in_addr a;
    if (inet_pton(AF_INET, h, &a) == 1) return true;
    static const char *suffixes[] = {".home.arpa", ".local", ".localhost"};
    for (size_t i = 0; i < sizeof suffixes / sizeof suffixes[0]; i++) {
        size_t n = strlen(suffixes[i]);
        if (length > n && !strcmp(h + length - n, suffixes[i])) return true;
    }
    return false;
}
static bool local_peer(struct MHD_Connection *c) {
    const union MHD_ConnectionInfo *i =
        MHD_get_connection_info(c, MHD_CONNECTION_INFO_CLIENT_ADDRESS);
    if (!i || !i->client_addr || i->client_addr->sa_family != AF_INET)
        return false;
    const struct sockaddr_in *a = (const struct sockaddr_in *)i->client_addr;
    return (ntohl(a->sin_addr.s_addr) >> 24) == 127;
}
static bool authorized(struct MHD_Connection *c) {
    const char *h = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Authorization");
    if (!h || strncmp(h, "Bearer ", 7) || strlen(h + 7) != 64)
        return false;
    bool yes = false;
    pthread_mutex_lock(&orbit.mutex);
    const time_t now = time(NULL);
    for (size_t i = 0; i < orbit.token_count; i++)
        if (CRYPTO_memcmp(h + 7, orbit.tokens[i], 64) == 0) {
            yes = true;
            /* Saved at most hourly per device; a new pairing replaces the
             * one unused for longest when every slot is taken. */
            if (now - orbit.token_used[i] >= 3600 || now < orbit.token_used[i]) {
                orbit.token_used[i] = now;
                (void)state_save_locked();
            }
        }
    pthread_mutex_unlock(&orbit.mutex);
    return yes;
}
/* The console's LAN address for the TV app and startup notification: the
 * source address the default route would use. Connecting a UDP socket sends nothing, and
 * 192.0.2.1 (TEST-NET-1) is never contacted. Empty without a route. */
void orbit_lan_address(char *out, size_t cap) {
    out[0] = 0;
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0)
        return;
    struct sockaddr_in peer = {0}, self = {0};
    peer.sin_family = AF_INET;
    peer.sin_port = htons(53);
    inet_pton(AF_INET, "192.0.2.1", &peer.sin_addr);
    socklen_t length = sizeof self;
    if (!connect(fd, (const struct sockaddr *)&peer, sizeof peer) &&
        !getsockname(fd, (struct sockaddr *)&self, &length) && self.sin_family == AF_INET &&
        self.sin_addr.s_addr != 0 && (ntohl(self.sin_addr.s_addr) >> 24) != 127 &&
        !inet_ntop(AF_INET, &self.sin_addr, out, (socklen_t)cap))
        out[0] = 0;
    close(fd);
}
static cJSON *storage_json(void) {
    Storage s[ORBIT_MAX_STORAGE];
    size_t n = storage_list(s);
    cJSON *a = cJSON_CreateArray();
    pthread_mutex_lock(&orbit.mutex);
    for (size_t i = 0; i < n; i++) {
        cJSON *o = cJSON_CreateObject();
        cJSON_AddStringToObject(o, "id", s[i].id);
        cJSON_AddStringToObject(o, "label", s[i].label);
        char path[540];
        snprintf(path, sizeof path, "%s/homebrew", s[i].root);
        cJSON_AddStringToObject(o, "path", path);
        cJSON_AddNumberToObject(o, "freeBytes", (double)s[i].free_bytes);
        cJSON_AddNumberToObject(o, "totalBytes", (double)s[i].total_bytes);
        uint64_t pending = storage_pending_locked(&s[i], NULL);
        cJSON_AddNumberToObject(o, "pendingBytes", (double)pending);
        cJSON_AddNumberToObject(o, "projectedFreeBytes", (double)s[i].free_bytes - (double)pending);
        cJSON_AddBoolToObject(o, "external", s[i].external);
        cJSON_AddItemToArray(a, o);
    }
    pthread_mutex_unlock(&orbit.mutex);
    return a;
}
/* Files' download links: the ticket is the authority (a browser's download can't
 * send the pairing token). One file, whole or one byte range, never cached. */
typedef struct { int fd; uint64_t start, length; } FileResponse;
static ssize_t file_response_read(void *cls, uint64_t pos, char *buffer, size_t max) {
    FileResponse *file = cls;
    if (pos >= file->length) return MHD_CONTENT_READER_END_OF_STREAM;
    if (max > file->length - pos) max = (size_t)(file->length - pos);
    ssize_t count;
    do count = pread(file->fd, buffer, max, (off_t)(file->start + pos));
    while (count < 0 && errno == EINTR);
    return count > 0 ? count : MHD_CONTENT_READER_END_WITH_ERROR;
}
static void file_response_close(void *cls) {
    FileResponse *file = cls;
    close(file->fd);
    free(file);
}
static enum MHD_Result file_download(struct MHD_Connection *c, const char *rest) {
    const char *slash = strchr(rest, '/');
    size_t n = slash ? (size_t)(slash - rest) : strlen(rest);
    char ticket[33] = {0}, name[256], e[256] = {0};
    if (n != 32 || strspn(rest, "0123456789abcdef") < 32)
        return error(c, 404, "This link has expired. Save the file again from Files.");
    memcpy(ticket, rest, 32);
    int fd = -1;
    int64_t size = 0;
    int code = files_download_open(ticket, &fd, &size, name, sizeof name, e, sizeof e);
    if (code != 200) return error(c, (unsigned)code, e);
    int64_t start = 0, end = size - 1;
    const char *range = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Range");
    bool partial = range != NULL;
    if (partial) {
        char *after = NULL;
        bool ok = !strncmp(range, "bytes=", 6) && !strchr(range, ',');
        if (ok && range[6] == '-') {
            long long last = strtoll(range + 7, &after, 10);
            ok = after != range + 7 && !*after && last > 0;
            start = ok ? (last >= size ? 0 : size - last) : 0;
        } else if (ok) {
            start = strtoll(range + 6, &after, 10);
            ok = after != range + 6 && *after == '-';
            if (ok && after[1]) {
                char *tail = NULL;
                long long last = strtoll(after + 1, &tail, 10);
                ok = !*tail && last >= start;
                if (last < end) end = last;
            }
        }
        if (!ok || start < 0 || start >= size) {
            close(fd);
            struct MHD_Response *r = MHD_create_response_from_buffer(0, (void *)"", MHD_RESPMEM_PERSISTENT);
            if (!r) return MHD_NO;
            char unsatisfied[64];
            snprintf(unsatisfied, sizeof unsatisfied, "bytes */%lld", (long long)size);
            MHD_add_response_header(r, "Content-Range", unsatisfied);
            enum MHD_Result rc = MHD_queue_response(c, 416, r);
            MHD_destroy_response(r);
            return rc;
        }
    }
    FileResponse *file = malloc(sizeof *file);
    if (!file) {
        close(fd);
        return MHD_NO;
    }
    *file = (FileResponse){fd, (uint64_t)start, (uint64_t)(end - start + 1)};
    /* MHD's sendfile fast path truncates responses on the PS5 SDK. Use bounded
     * reads and MHD's normal socket writer, including ranged downloads. */
    struct MHD_Response *r = MHD_create_response_from_callback(file->length, 64 * 1024,
        file_response_read, file, file_response_close);
    if (!r) {
        file_response_close(file);
        return MHD_NO;
    }
    /* filename= keeps to safe ASCII; filename*= carries the real name. */
    char plain[256], encoded[800], disposition[1200];
    size_t p = 0, q = 0;
    for (const unsigned char *s = (const unsigned char *)name; *s && p < sizeof plain - 1; s++)
        plain[p++] = *s >= 0x20 && *s < 0x7f && *s != '"' && *s != '\\' && *s != '%' ? (char)*s : '_';
    plain[p] = 0;
    for (const unsigned char *s = (const unsigned char *)name; *s && q < sizeof encoded - 4; s++)
        q += (size_t)(strchr("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~", *s)
                          ? snprintf(encoded + q, sizeof encoded - q, "%c", *s)
                          : snprintf(encoded + q, sizeof encoded - q, "%%%02X", *s));
    snprintf(disposition, sizeof disposition, "attachment; filename=\"%s\"; filename*=UTF-8''%s", plain, encoded);
    MHD_add_response_header(r, "Content-Type", "application/octet-stream");
    MHD_add_response_header(r, "Content-Disposition", disposition);
    MHD_add_response_header(r, "Accept-Ranges", "bytes");
    MHD_add_response_header(r, "X-Content-Type-Options", "nosniff");
    MHD_add_response_header(r, "Referrer-Policy", "no-referrer");
    MHD_add_response_header(r, "Cache-Control", "no-store");
    MHD_add_response_header(r, "Content-Security-Policy", "default-src 'none'; frame-ancestors 'none'");
    if (partial) {
        char span[96];
        snprintf(span, sizeof span, "bytes %lld-%lld/%lld", (long long)start, (long long)end, (long long)size);
        MHD_add_response_header(r, "Content-Range", span);
    }
    enum MHD_Result rc = MHD_queue_response(c, partial ? 206 : 200, r);
    MHD_destroy_response(r);
    return rc;
}
typedef struct { unsigned host, origin, site; } AuthorityHeaders;
static enum MHD_Result authority_header(void *cls, enum MHD_ValueKind kind,
                                      const char *key, const char *value) {
    (void)kind; (void)value;
    AuthorityHeaders *headers = cls;
    if (!strcasecmp(key, "Host")) headers->host++;
    if (!strcasecmp(key, "Origin")) headers->origin++;
    if (!strcasecmp(key, "Sec-Fetch-Site")) headers->site++;
    return MHD_YES;
}
static enum MHD_Result route(struct MHD_Connection *c, const char *url, const char *method,
                             Request *req) {
    AuthorityHeaders authority = {0};
    MHD_get_connection_values(c, MHD_HEADER_KIND, authority_header, &authority);
    if (authority.host != 1 || authority.origin > 1 || authority.site > 1)
        return error(c, 403, "Origin does not match this console.");
    const char *host = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Host");
    if (!local_host(host))
        return error(c, 403, "Use the console IP address or a .local or .home.arpa hostname to access Orbit.");
    bool get = !strcmp(method, "GET"), post = !strcmp(method, "POST");
    if (!get && !post)
        return error(c, 405, "Method not supported.");
    const char *origin = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Origin");
    char expected[270];
    snprintf(expected, sizeof expected, "http://%s", host);
    if (origin && strcasecmp(origin, expected))
        return error(c, 403, "Origin does not match this console.");
    const char *site = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Sec-Fetch-Site");
    if (!strncmp(url, "/api/", 5) && site && strcmp(site, "same-origin") && strcmp(site, "none"))
        return error(c, 403, "Open Orbit directly on this console or your local network.");
    if (post) {
        const char *ct = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Content-Type");
        if (!ct || (strcmp(url, "/api/v1/receive/chunk") ? strncasecmp(ct, "application/json", 16) : strcmp(ct, "application/octet-stream")))
            return error(c, 415, "Use application/json.");
    }
    /* Workers may release their snapshots during shutdown. Keep only the
     * retained service/update status readable while those workers drain. */
    if (orbit_is_stopping() && (post ||
        (!strncmp(url, "/api/", 5) && strcmp(url, "/api/v1/system") &&
         strcmp(url, "/api/v1/updates"))))
        return error(c, 503, "Orbit is stopping. Wait for shutdown before starting the saved payload.");
    if (get && !strncmp(url, "/api/v1/files/download/", 23))
        return file_download(c, url + 23);
    if (!strcmp(url, "/api/v1/zero/companion")) {
        if (!authorized(c)) return error(c,401,"Pair this device first.");
        if (get) return json_response(c,200,zero_companion_status(local_peer(c)));
        const union MHD_ConnectionInfo *info=MHD_get_connection_info(c,MHD_CONNECTION_INFO_CLIENT_ADDRESS);
        char peer[INET_ADDRSTRLEN]="",message[192]="";
        if(info && info->client_addr && info->client_addr->sa_family==AF_INET)
            inet_ntop(AF_INET,&((const struct sockaddr_in *)info->client_addr)->sin_addr,peer,sizeof peer);
        cJSON *input=cJSON_Parse((const char *)req->body);
        int code=zero_companion_update(input,peer,local_peer(c),message,sizeof message);cJSON_Delete(input);
        return code>=400?error(c,code,message):json_response(c,200,zero_companion_status(false));
    }
    if (!strcmp(url, "/api/v1/zero/probe")) {
        if (!authorized(c)) return error(c,401,"Pair this device first.");
        if (get) return json_response(c,200,zero_probe_status());
        cJSON *input = cJSON_Parse((const char *)req->body); char message[256] = {0};
        int code = zero_probe_request(json_text(input,"releaseId"),message,sizeof message); cJSON_Delete(input);
        return code >= 400 ? error(c,code,message) : json_response(c,code,zero_probe_status());
    }
    if (!strcmp(url, "/api/v1/links")) {
        if (!authorized(c)) return error(c, 401, "Pair this device first.");
        if (get) return json_response(c, 200, links_status());
        cJSON *input = cJSON_Parse((const char *)req->body);
        char message[256] = {0};
        int code = links_request(input, message, sizeof message);
        cJSON_Delete(input);
        return code == 202 ? json_response(c, 202, links_status()) : error(c, (unsigned)code, message);
    }
    if (!strcmp(url, "/api/v1/zero/link")) {
        if (!authorized(c)) return error(c, 401, "Pair this device first.");
        if (get) return json_response(c, 200, zero_link_status());
        cJSON *input = cJSON_Parse((const char *)req->body);
        char message[256] = {0};
        int code = zero_link_request(input, message, sizeof message);
        cJSON_Delete(input);
        return code == 202 ? json_response(c, 202, zero_link_status()) : error(c, (unsigned)code, message);
    }
    if (!strncmp(url, "/api/v1/receive", 15) && (!url[15] || url[15] == '/')) {
        if (!authorized(c)) return error(c, 401, "Pair this device first.");
        const char *auth = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Authorization");
        /* A freshly paired client may retain its former receiver identity by
         * proving possession of the former secret too. The old secret alone
         * never authorizes a request; normal bearer authorization above is
         * mandatory. Receiver ownership and all file checks remain unchanged. */
        const char *previous = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "X-Orbit-Previous-Pairing");
        if (previous && (strlen(previous) != 64 || strspn(previous, "0123456789abcdef") != 64))
            return error(c, 400, "Invalid previous pairing proof.");
        unsigned char hash[32]; unsigned length = 0; char owner[65];
        if (!EVP_Digest(previous ? previous : auth + 7, 64, hash, &length, EVP_sha256(), NULL) || length != 32)
            return error(c, 503, "Could not identify the paired client.");
        for (int i = 0; i < 32; i++) snprintf(owner + i * 2, 3, "%02x", hash[i]);
        if (get && !strcmp(url, "/api/v1/receive")) return json_response(c, 200, receive_status(owner));
        if (!post) return error(c, 405, "Method not supported.");
        char message[256] = {0}; int code;
        if (!strcmp(url, "/api/v1/receive/recover")) {
            cJSON *input = cJSON_Parse((const char *)req->body);
            if (!cJSON_IsObject(input)) { cJSON_Delete(input); return error(c, 400, "Invalid receiver request."); }
            cJSON *recovery = NULL;
            code = receive_recover(input, owner, message, sizeof message, &recovery);
            cJSON_Delete(input);
            if (recovery) return json_response(c, code, recovery);
        } else if (!strcmp(url, "/api/v1/receive/bundle")) {
            cJSON *input = cJSON_Parse((const char *)req->body);
            if (!cJSON_IsObject(input)) { cJSON_Delete(input); return error(c, 400, "Invalid receiver request."); }
            code = receive_bundle(json_text(input, "action"), input, owner, message, sizeof message);
            cJSON_Delete(input);
        } else if (!strcmp(url, "/api/v1/receive/chunk")) {
            code = receive_chunk(MHD_lookup_connection_value(c,MHD_HEADER_KIND,"X-Orbit-Transfer"),
                MHD_lookup_connection_value(c,MHD_HEADER_KIND,"X-Orbit-Offset"),
                MHD_lookup_connection_value(c,MHD_HEADER_KIND,"X-Orbit-SHA256"),
                &req->body, req->length, owner, message, sizeof message);
        } else {
            const char *action = !strcmp(url,"/api/v1/receive") ? "begin" :
                !strcmp(url,"/api/v1/receive/resume") ? "resume" :
                !strcmp(url,"/api/v1/receive/finish") ? "finish" :
                !strcmp(url,"/api/v1/receive/cancel") ? "cancel" :
                !strcmp(url,"/api/v1/receive/abandon") ? "abandon" : "";
            cJSON *input = cJSON_Parse((const char *)req->body);
            if (!*action || !cJSON_IsObject(input)) { cJSON_Delete(input); return error(c,400,"Invalid receiver request."); }
            code = receive_command(action,input,owner,message,sizeof message); cJSON_Delete(input);
        }
        return code >= 400 ? error(c,code,message) : json_response(c,code,receive_status(owner));
    }
    if (get && !strcmp(url, "/api/v1/system")) {
        cJSON *o = cJSON_CreateObject();
        cJSON_AddItemToObject(o, "power", power_status());
        cJSON_AddStringToObject(o, "name", "Orbit Store");
        cJSON_AddStringToObject(o, "version", ORBIT_VERSION);
        cJSON_AddStringToObject(o, "instanceId", orbit.instance_id);
        cJSON_AddBoolToObject(o, "stopping", orbit_is_stopping());
        cJSON_AddNumberToObject(o, "receiveProtocol", 1);
        cJSON_AddNumberToObject(o, "zeroLinkProtocol", 1);
        /* POST /api/v1/links and replace-link: downloads from pasted links. */
        cJSON_AddNumberToObject(o, "linksProtocol", 1);
        /* /api/v1/space: Free up space. */
        cJSON_AddNumberToObject(o, "spaceProtocol", 1);
        cJSON_AddNumberToObject(o, "packageInstallProtocol", 1);
        cJSON_AddNumberToObject(o, "packageStreamProtocol", 1);
        /* Folder transfers are an addition; protocol 1 clients are unaffected. */
        cJSON_AddNumberToObject(o, "receiveFolders", 1);
        cJSON_AddNumberToObject(o, "receivePairingRecovery", 1);
        cJSON_AddNumberToObject(o, "receiveSocketBuffer", atomic_load(&listener_receive_buffer));
        cJSON_AddBoolToObject(o, "receiveAvailable", receive_available());
        cJSON_AddStringToObject(o, "platform", ORBIT_PLATFORM);
        cJSON_AddBoolToObject(o, "paired", authorized(c));
        cJSON_AddBoolToObject(o, "localSessionAvailable", local_peer(c));
#if defined(ORBIT_DESKTOP) && !defined(ORBIT_TEST)
        cJSON_AddBoolToObject(o, "pairNotificationAvailable", false);
#else
        cJSON_AddBoolToObject(o, "pairNotificationAvailable", true);
#endif
        cJSON_AddBoolToObject(o, "consoleValidated", false);
        cJSON_AddStringToObject(o, "targetFirmware", "12.60 / Relapse");
        char firmware[16];
        firmware_text(orbit.firmware, firmware, sizeof firmware);
        if (*firmware) cJSON_AddStringToObject(o, "firmware", firmware);
        cJSON_AddStringToObject(o, "ps5PackageFirmware", firmware_package_limit());
        /* GET/POST /api/v1/bundles: Get everything (a game and its add-ons). */
        cJSON_AddNumberToObject(o, "bundleProtocol", 1);
        pthread_mutex_lock(&orbit.mutex);
        cJSON_AddBoolToObject(o, "stateHealthy", !orbit.state_failed);
        cJSON_AddNumberToObject(o, "catalogueRevision", orbit.catalog_revision);
        cJSON_AddNumberToObject(o, "remoteGeneration", remote_sources_generation_locked());
        cJSON_AddStringToObject(o, "preferredStorage", orbit.preferred_storage);
        cJSON_AddBoolToObject(o, "deleteArchives", orbit.delete_archives);
        cJSON_AddBoolToObject(o, "extractArchives", orbit.extract_archives);
        cJSON_AddBoolToObject(o, "downloadNotifications", orbit.download_notifications);
        cJSON *events = cJSON_AddObjectToObject(o, "notificationEvents");
        for (unsigned i = 0; notify_event_name(i); i++)
            cJSON_AddBoolToObject(events, notify_event_name(i), orbit.notify_events & (1u << i));
        cJSON_AddBoolToObject(o, "deletePackages", orbit.delete_packages);
        cJSON_AddStringToObject(o, "historyFiles", *orbit.history_files ? orbit.history_files : "ask");
        cJSON_AddBoolToObject(o, "historyRemovalAvailable", true);
        cJSON_AddBoolToObject(o, "ntfyEnabled", ntfy_enabled());
        cJSON_AddNumberToObject(o, "concurrentDownloads", orbit.concurrent_downloads);
        cJSON_AddNumberToObject(o, "downloadConnections", orbit.download_connections);
        download_policy_json(o, &orbit.download_policy);
        cJSON_AddNumberToObject(o, "httpPort", orbit.port);
        cJSON_AddStringToObject(o, "launcherStatus", orbit.launcher_status);
        cJSON_AddStringToObject(o, "launcherError", orbit.launcher_error);
        cJSON_AddStringToObject(o, "launcherRegistrationMethod",
                                orbit.launcher_registration_method);
        pthread_mutex_unlock(&orbit.mutex);
        return json_response(c, 200, o);
    }
    if (get && !strcmp(url, "/api/v1/catalog/updates"))
        return json_response(c, 200, catalog_status());
    if (get && !strcmp(url, "/api/v1/catalog/metadata")) {
        const char *ids = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "ids");
        size_t count = ids && *ids ? 1 : 0;
        if (ids && strlen(ids) > 32 * 24 - 1) return error(c, 400, "Request at most 32 catalogue entries.");
        for (const char *at = ids; at && (at = strchr(at, ',')); at++) count++;
        if (!count || count > 32) return error(c, 400, "Request at most 32 catalogue entries.");
        pthread_mutex_lock(&orbit.mutex);
        cJSON *o = catalog_archive_page_locked(ids);
        pthread_mutex_unlock(&orbit.mutex);
        return o ? json_response(c, 200, o) : error(c, 503, "Orbit is short of memory. Try again shortly.");
    }
    if (get && (!strcmp(url, "/api/v1/catalog") || !strcmp(url, "/api/v1/addons")))
        return catalog_response(c, !strcmp(url, "/api/v1/addons"));
    if (get && !strcmp(url, "/api/v1/community-title")) {
        if (!authorized(c)) return error(c, 401, "Pair this device first.");
        const char *id = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "release");
        pthread_mutex_lock(&orbit.mutex);
        Release storage;
        const Release *live = id ? release_find_into_locked(id, &storage) : NULL;
        cJSON *o = NULL;
        if (live) {
            Release selected = *live;
            if (selected.addon_id[0] && !strcmp(selected.remote_catalog_id, CATALOG_ARCHIVE_SOURCE)) {
                o = cJSON_CreateObject();
                if (!cJSON_AddArrayToObject(o, "releases") || !cJSON_AddArrayToObject(o, "pspkg")) {
                    cJSON_Delete(o);
                    o = NULL;
                }
            } else o = remote_title_options_locked(&selected);
            if (o && !catalog_archive_detail_locked(o, &selected)) {
                cJSON_Delete(o);
                o = NULL;
            }
        }
        pthread_mutex_unlock(&orbit.mutex);
        return o ? json_response(c, 200, o) : error(c, 404, "This download option is no longer available.");
    }
    if (get && !strcmp(url, "/api/v1/community-metadata")) {
        if (!authorized(c)) return error(c, 401, "Pair this device first.");
        const char *ids = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "ids");
        size_t count = ids && *ids ? 1 : 0;
        for (const char *at = ids; at && (at = strchr(at, ',')); at++) count++;
        if (count > METADATA_REQUEST_LIMIT) return error(c, 400, "Request at most 32 metadata options at a time.");
        pthread_mutex_lock(&orbit.mutex);
        cJSON *o = remote_metadata_json_locked(ids);
        pthread_mutex_unlock(&orbit.mutex);
        return o ? json_response(c, 200, o) : error(c, 503, "Orbit is short of memory. Try again shortly.");
    }
    if (!strcmp(url, "/api/v1/sources")) {
        if (!get) return error(c, 405, "Method not supported.");
        pthread_mutex_lock(&orbit.mutex);
        cJSON *o = sources_json_locked();
        pthread_mutex_unlock(&orbit.mutex);
        return json_response(c, 200, o);
    }
    if (get && !strcmp(url, "/api/v1/session")) {
        if (!local_peer(c))
            return error(c, 403, "Pair this device using the code shown on your PS5.");
        char address[INET_ADDRSTRLEN];
        orbit_lan_address(address, sizeof address);
        cJSON *o = cJSON_CreateObject();
        cJSON_AddStringToObject(o, "address", address);
        pthread_mutex_lock(&orbit.mutex);
        if (!orbit.token_count) {
            random_hex(orbit.tokens[0], 32);
            orbit.token_count = 1;
        }
        int rc = state_save_locked();
        cJSON_AddStringToObject(o, "token", orbit.tokens[0]);
        cJSON_AddStringToObject(o, "pairCode", orbit.pair_code);
        pthread_mutex_unlock(&orbit.mutex);
        if (rc) {
            cJSON_Delete(o);
            return error(c, 503, "Could not save pairing.");
        }
        return json_response(c, 200, o);
    }
    cJSON *input = NULL;
    if (post) {
        input = cJSON_Parse((const char *)req->body);
        if (!cJSON_IsObject(input)) {
            cJSON_Delete(input);
            return error(c, 400, "Expected a JSON object.");
        }
    }
    if (post && !strcmp(url, "/api/v1/pair/show")) {
        cJSON_Delete(input);
        struct timespec clock;
        if (clock_gettime(CLOCK_MONOTONIC, &clock))
            return error(c, 503, "Could not show the pairing code. Try again.");
        pthread_mutex_lock(&orbit.mutex);
        time_t remaining = orbit.pair_notify_after - clock.tv_sec;
        int rc = 0;
        if (remaining <= 0) {
            rc = pairing_notify();
            /* Failed notifications are throttled too, so repeated requests cannot flood the API. */
            orbit.pair_notify_after = clock.tv_sec + 30;
        }
        pthread_mutex_unlock(&orbit.mutex);
        cJSON *o = cJSON_CreateObject();
        cJSON_AddNumberToObject(o, "retryAfter", remaining > 0 ? (double)remaining : 30);
        if (remaining > 0)
            cJSON_AddStringToObject(o, "error", "Wait a moment before showing the code again.");
        else if (rc)
            cJSON_AddStringToObject(
                o, "error",
                "Could not show a notification. Open Pair devices in Orbit on your PS5.");
        else
            cJSON_AddBoolToObject(o, "shown", true);
        /* Only the console displays the code. This response never grants a session or token. */
        return json_response(c, remaining > 0 ? 429 : rc ? 503 : 200, o);
    }
    if (post && !strcmp(url, "/api/v1/pair")) {
        pthread_mutex_lock(&orbit.mutex);
        time_t now = time(NULL);
        int code = 200;
        char token[65] = {0};
        if (now < orbit.pair_locked_until)
            code = 429;
        else if (strlen(json_text(input, "code")) != 6 ||
                 CRYPTO_memcmp(json_text(input, "code"), orbit.pair_code, 6) != 0) {
            code = 403;
            if (++orbit.pair_failures >= 5) {
                orbit.pair_locked_until = now + 60;
                orbit.pair_failures = 0;
            }
        } else {
            /* With all 16 slots taken, the pairing unused for longest makes
             * way; that device is asked to pair again. Slot 0 is the console's
             * own session and is never replaced. */
            const size_t count = orbit.token_count;
            size_t slot = count;
            if (slot == 16) {
                slot = 1;
                for (size_t i = 2; i < 16; i++)
                    if (orbit.token_used[i] < orbit.token_used[slot]) slot = i;
            }
            char replaced[65];
            const time_t replaced_used = orbit.token_used[slot];
            copy_text(replaced, sizeof replaced, orbit.tokens[slot]);
            random_hex(token, 32);
            copy_text(orbit.tokens[slot], 65, token);
            orbit.token_used[slot] = now;
            if (slot == count) orbit.token_count++;
            orbit.pair_failures = 0;
            if (state_save_locked()) {
                copy_text(orbit.tokens[slot], 65, replaced);
                orbit.token_used[slot] = replaced_used;
                orbit.token_count = count;
                code = 503;
            }
            OPENSSL_cleanse(replaced, sizeof replaced);
        }
        pthread_mutex_unlock(&orbit.mutex);
        cJSON_Delete(input);
        if (code != 200)
            return error(c, (unsigned)code,
                         code == 429   ? "Too many attempts. Wait one minute."
                                       : "Pairing failed. Check the console code.");
        cJSON *o = cJSON_CreateObject();
        cJSON_AddStringToObject(o, "token", token);
        return json_response(c, 200, o);
    }
    if (!strncmp(url, "/api/", 5)) {
        if (!authorized(c)) {
            cJSON_Delete(input);
            return error(c, 401, "Pair this device with your PS5 to continue.");
        }
        if (post && !strcmp(url, "/api/v1/installations/stream")) {
            const union MHD_ConnectionInfo *info = MHD_get_connection_info(c, MHD_CONNECTION_INFO_CLIENT_ADDRESS);
            char peer[INET_ADDRSTRLEN] = "", e[256] = "";
            if (info && info->client_addr && info->client_addr->sa_family == AF_INET)
                inet_ntop(AF_INET, &((const struct sockaddr_in *)info->client_addr)->sin_addr, peer, sizeof peer);
            int code = packages_stream(input, peer, e, sizeof e); cJSON_Delete(input);
            return code == 202 ? json_response(c, 202, packages_status()) : error(c, (unsigned)code, e);
        }
        if (post && !strcmp(url, "/api/v1/installations/files")) {
            char e[256] = {0}; int code = 200;
            cJSON *o = packages_remove_files(input, &code, e, sizeof e); cJSON_Delete(input);
            return o ? json_response(c, 200, o) : error(c, (unsigned)code, e);
        }
        if ((get || post) && !strcmp(url, "/api/v1/installations")) {
            char e[256] = {0};
            int code = post ? packages_action(input, e, sizeof e) : 200;
            cJSON_Delete(input);
            return code == 200 || code == 202 ? json_response(c, (unsigned)code, packages_status()) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/storage"))
            return json_response(c, 200, storage_json());
        if (post && !strcmp(url, "/api/v1/files/list")) {
            char e[256] = {0};
            int code = 200;
            cJSON *o = files_list(input, &code, e, sizeof e);
            cJSON_Delete(input);
            return o ? json_response(c, 200, o) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/files/status")) {
            cJSON_Delete(input);
            return json_response(c, 200, files_status());
        }
        if (post && !strcmp(url, "/api/v1/files/action")) {
            char e[256] = {0};
            int code = files_action(input, e, sizeof e);
            cJSON_Delete(input);
            return code < 300 ? json_response(c, (unsigned)code, files_status()) : error(c, (unsigned)code, e);
        }
        if (post && !strcmp(url, "/api/v1/files/link")) {
            char e[256] = {0};
            cJSON *o = NULL;
            int code = files_link(input, &o, e, sizeof e);
            cJSON_Delete(input);
            return o ? json_response(c, 200, o) : error(c, (unsigned)code, e);
        }
        if ((get || post) && !strcmp(url, "/api/v1/space")) {
            char e[256] = {0}; int code = 200;
            const char *action = post ? json_text(input, "action") : "";
            cJSON *o = NULL;
            if (!post) o = space_status();
            else if (!strcmp(action, "list")) o = space_list(json_text(input, "storageId"), &code, e, sizeof e);
            else if (!strcmp(action, "delete")) { code = space_delete(input, e, sizeof e); if (code == 202) o = space_status(); }
            else { code = 400; copy_text(e, sizeof e, "Expected list or delete."); }
            cJSON_Delete(input);
            return o ? json_response(c, (unsigned)code, o) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/history")) { cJSON_Delete(input); return json_response(c, 200, history_status()); }
        if (post && !strcmp(url, "/api/v1/history")) {
            char e[256] = {0}; int code;
            if (!strcmp(json_text(input, "action"), "preview")) {
                cJSON *o = history_preview(input, &code, e, sizeof e); cJSON_Delete(input);
                return o ? json_response(c, (unsigned)code, o) : error(c, (unsigned)code, e);
            }
            code = history_action(input, e, sizeof e); cJSON_Delete(input);
            return code < 300 ? json_response(c, (unsigned)code, history_status()) : error(c, (unsigned)code, e);
        }
        if ((get || post) && !strcmp(url, "/api/v1/power")) {
            char e[256] = {0};
            int code = post ? power_action(input, e, sizeof e) : 200;
            cJSON_Delete(input);
            return code < 300 ? json_response(c, 200, power_status()) : error(c, (unsigned)code, e);
        }
        if (post && !strcmp(url, "/api/v1/power/work")) {
            const char *auth = MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Authorization");
            char e[256] = {0};
            int code = power_client_work(input, auth + 7, e, sizeof e);
            cJSON_Delete(input);
            return code < 300 ? json_response(c, 200, power_status()) : error(c, (unsigned)code, e);
        }
        if ((get || post) && !strcmp(url, "/api/v1/settings/downloads")) {
            const cJSON *limit = cJSON_GetObjectItemCaseSensitive(input, "concurrentDownloads");
            if (post && limit && (!cJSON_IsNumber(limit) || limit->valuedouble < 1 ||
                limit->valuedouble > ORBIT_MAX_DOWNLOADS || limit->valuedouble != limit->valueint)) {
                cJSON_Delete(input);
                return error(c, 400, "Choose a whole number from 1 to 8.");
            }
            const cJSON *connections = cJSON_GetObjectItemCaseSensitive(input, "downloadConnections");
            if (post && connections && (!cJSON_IsNumber(connections) || connections->valuedouble < 1 ||
                connections->valuedouble > ORBIT_MAX_RANGES || connections->valuedouble != connections->valueint)) {
                cJSON_Delete(input);
                return error(c, 400, "Choose 1 to 64 connections per download.");
            }
            pthread_mutex_lock(&orbit.mutex);
            unsigned previous = orbit.concurrent_downloads, previous_connections = orbit.download_connections;
            DownloadPolicy previous_policy = orbit.download_policy;
            if (post && (!cJSON_IsObject(input) || !input->child ||
                         !download_policy_patch(input, &orbit.download_policy))) {
                pthread_mutex_unlock(&orbit.mutex);
                cJSON_Delete(input);
                return error(c, 400, "Use retries 0–10, delay 1–300 seconds, timeout 15–600 seconds and minimum speed 1–1024 KiB/s.");
            }
            if (post && limit) orbit.concurrent_downloads = (unsigned)limit->valueint;
            if (post && connections) orbit.download_connections = (unsigned)connections->valueint;
            int rc = post ? state_save_locked() : 0;
            if (rc) { orbit.concurrent_downloads = previous; orbit.download_connections = previous_connections; orbit.download_policy = previous_policy; }
            else if (post) pthread_cond_broadcast(&orbit.changed);
            cJSON *o = cJSON_CreateObject();
            cJSON_AddNumberToObject(o, "concurrentDownloads", orbit.concurrent_downloads);
            cJSON_AddNumberToObject(o, "downloadConnections", orbit.download_connections);
            download_policy_json(o, &orbit.download_policy);
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            if (rc) {
                cJSON_Delete(o);
                return error(c, 503, "Could not save the setting.");
            }
            return json_response(c, 200, o);
        }
        if ((get || post) && !strcmp(url, "/api/v1/settings/notifications")) {
            /* console (or 1.5.0's downloadNotifications): notifications on this PS5. events:
             * {downloadFinished…: bool}, any of them, chosen for the PS5 and ntfy alike. */
            const cJSON *value = cJSON_GetObjectItemCaseSensitive(input, "console");
            if (!value) value = cJSON_GetObjectItemCaseSensitive(input, "downloadNotifications");
            const cJSON *events = cJSON_GetObjectItemCaseSensitive(input, "events"), *event;
            bool valid = (!value || cJSON_IsBool(value)) && (!events || cJSON_IsObject(events)) && (value || events);
            unsigned chosen = 0, cleared = 0;
            const cJSON *event_map = cJSON_IsObject(events) ? events : NULL;
            cJSON_ArrayForEach(event, event_map) {
                unsigned i = 0;
                while (notify_event_name(i) && strcmp(event->string, notify_event_name(i))) i++;
                if (!notify_event_name(i) || !cJSON_IsBool(event)) valid = false;
                else if (cJSON_IsTrue(event)) chosen |= 1u << i;
                else cleared |= 1u << i;
            }
            if (post && !valid) {
                cJSON_Delete(input);
                return error(c, 400, "Expected console or events.");
            }
            pthread_mutex_lock(&orbit.mutex);
            bool previous = orbit.download_notifications;
            unsigned previous_events = orbit.notify_events;
            if (post && value) orbit.download_notifications = cJSON_IsTrue(value);
            if (post) orbit.notify_events = (orbit.notify_events | chosen) & ~cleared;
            int rc = post ? state_save_locked() : 0;
            if (rc) {
                orbit.download_notifications = previous;
                orbit.notify_events = previous_events;
            }
            cJSON *o = cJSON_CreateObject();
            cJSON_AddBoolToObject(o, "console", orbit.download_notifications);
            cJSON_AddBoolToObject(o, "downloadNotifications", orbit.download_notifications);
            cJSON *list = cJSON_AddObjectToObject(o, "events");
            for (unsigned i = 0; notify_event_name(i); i++)
                cJSON_AddBoolToObject(list, notify_event_name(i), orbit.notify_events & (1u << i));
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            if (rc) {
                cJSON_Delete(o);
                return error(c, 503, "Could not save the setting.");
            }
            if (post) updates_wake();
            return json_response(c, 200, o);
        }
        if ((get || post) && !strcmp(url, "/api/v1/settings/installation")) {
            const cJSON *value = cJSON_GetObjectItemCaseSensitive(input, "deletePackages");
            if (post && !cJSON_IsBool(value)) {
                cJSON_Delete(input);
                return error(c, 400, "Expected deletePackages.");
            }
            pthread_mutex_lock(&orbit.mutex);
            bool previous = orbit.delete_packages;
            if (post) orbit.delete_packages = cJSON_IsTrue(value);
            int rc = post ? state_save_locked() : 0;
            if (rc) orbit.delete_packages = previous;
            cJSON *o = cJSON_CreateObject();
            cJSON_AddBoolToObject(o, "deletePackages", orbit.delete_packages);
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            if (rc) {
                cJSON_Delete(o);
                return error(c, 503, "Could not save the setting.");
            }
            return json_response(c, 200, o);
        }
        if ((get || post) && !strcmp(url, "/api/v1/settings/extraction")) {
            /* Either or both. Turning extraction off applies to downloads added
             * afterwards; queued ones keep the choice they were added with. */
            const cJSON *value = cJSON_GetObjectItemCaseSensitive(input, "deleteArchives");
            const cJSON *extract = cJSON_GetObjectItemCaseSensitive(input, "extractArchives");
            if (post && ((!value && !extract) || (value && !cJSON_IsBool(value)) || (extract && !cJSON_IsBool(extract)))) {
                cJSON_Delete(input);
                return error(c, 400, "Expected deleteArchives or extractArchives.");
            }
            pthread_mutex_lock(&orbit.mutex);
            bool previous = orbit.delete_archives, previous_extract = orbit.extract_archives;
            if (post && value) orbit.delete_archives = cJSON_IsTrue(value);
            if (post && extract) orbit.extract_archives = cJSON_IsTrue(extract);
            int rc = post ? state_save_locked() : 0;
            if (rc) { orbit.delete_archives = previous; orbit.extract_archives = previous_extract; }
            cJSON *o = cJSON_CreateObject();
            cJSON_AddBoolToObject(o, "deleteArchives", orbit.delete_archives);
            cJSON_AddBoolToObject(o, "extractArchives", orbit.extract_archives);
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            if (rc) {
                cJSON_Delete(o);
                return error(c, 503, "Could not save the setting.");
            }
            return json_response(c, 200, o);
        }
        if (post && !strcmp(url, "/api/v1/storage/preferred")) {
            const cJSON *id = cJSON_GetObjectItemCaseSensitive(input, "storageId");
            char e[256] = {0}, chosen[24] = {0};
            int code = 400;
            if (cJSON_IsString(id) && strlen(id->valuestring) < sizeof chosen) {
                copy_text(chosen, sizeof chosen, id->valuestring);
                code = storage_prefer(chosen, e, sizeof e);
            }
            cJSON_Delete(input);
            if (code != 200)
                return error(c, (unsigned)code, code == 400 ? "Expected storageId." : e);
            cJSON *o = cJSON_CreateObject();
            cJSON_AddStringToObject(o, "preferredStorage", chosen);
            return json_response(c, 200, o);
        }
        if (get && !strcmp(url, "/api/v1/game-version")) {
            const char *game = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "gameId");
            const char *platform = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "platform");
            const char *release = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "releaseId");
            char title_id[16], version[32];
            const char *request_id = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "request");
            int code = game_version_get(game, platform, release, request_id, title_id, version);
            if (code != 200 && code != 202)
                return error(c, (unsigned)code, code == 404 ? "This game has no version source for the selected platform."
                    : code == 503 ? "Version lookup is busy. Try again shortly." : "The game version could not be loaded.");
            cJSON *o = cJSON_CreateObject();
            if (code == 200) {
                cJSON_AddStringToObject(o, "version", version);
                cJSON_AddStringToObject(o, "titleId", title_id);
            } else cJSON_AddTrueToObject(o, "pending");
            return json_response(c, (unsigned)code, o);
        }
        if (get && (!strncmp(url, "/api/v1/art/", 12) || !strcmp(url, "/api/v1/artwork"))) {
            /* Catalogue artwork for the native TV app (backend/art.c). */
            bool browser_art = !strcmp(url, "/api/v1/artwork");
            char game[sizeof ((Release *)0)->game_id] = {0};
            const char *kind = NULL;
            if (!browser_art) {
                const char *id = url + 12, *slash = strchr(id, '/');
                if (!slash || slash == id || (size_t)(slash - id) >= sizeof game)
                    return error(c, 404, "Unknown artwork.");
                memcpy(game, id, (size_t)(slash - id));
                kind = slash + 1;
            }
            unsigned char *data = NULL;
            size_t size = 0;
            char mime[16] = {0};
            const char *request_id = MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "request");
            int code = browser_art ? art_get_urls(
                MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "src"),
                MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "fallback"),
                MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "kind"), request_id,
                &data, &size, mime, sizeof mime) : art_get(game, kind,
                    MHD_lookup_connection_value(c, MHD_GET_ARGUMENT_KIND, "catalogueOnly") != NULL, request_id,
                    &data, &size, mime, sizeof mime);
            if (code == 200) {
                struct MHD_Response *response = MHD_create_response_from_buffer_with_free_callback(size, data, art_response_free);
                if (!response) art_response_free(data);
                return send_response(c, 200, response, mime, "no-store");
            }
            if (code == 202) {
                cJSON *o = cJSON_CreateObject();
                cJSON_AddBoolToObject(o, "pending", true);
                return json_response(c, 202, o);
            }
            return error(c, (unsigned)code,
                         code == 404   ? "Unknown artwork."
                         : code == 503 ? "Artwork is busy. Try again shortly."
                                       : "This artwork could not be loaded.");
        }
        if (get && !strcmp(url, "/api/v1/debrid"))
            return json_response(c, 200, debrid_status());
        if (post && !strcmp(url, "/api/v1/debrid")) {
            char e[256] = {0};
            int code = debrid_action(input, e, sizeof e);
            cJSON *key = cJSON_GetObjectItemCaseSensitive(input, "apiKey");
            if (cJSON_IsString(key)) OPENSSL_cleanse(key->valuestring, strlen(key->valuestring));
            cJSON_Delete(input);
            return code == 200 || code == 202 ? json_response(c, (unsigned)code, debrid_status()) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/archive-account")) {
            cJSON_Delete(input);
            return json_response(c, 200, archive_account_status());
        }
        if (post && !strcmp(url, "/api/v1/archive-account")) {
            char e[256] = {0};
            int code = archive_account_action(input, e, sizeof e);
            if (code == 200) {
                pthread_mutex_lock(&orbit.mutex);
                remote_archive_account_changed_locked();
                pthread_mutex_unlock(&orbit.mutex);
            }
            const char *secrets[] = {"email", "password"};
            for (size_t i = 0; i < 2; i++) {
                cJSON *v = cJSON_GetObjectItemCaseSensitive(input, secrets[i]);
                if (cJSON_IsString(v)) OPENSSL_cleanse(v->valuestring, strlen(v->valuestring));
            }
            cJSON_Delete(input);
            return code == 200 ? json_response(c, 200, archive_account_status()) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/viking-pass")) {
            cJSON_Delete(input);
            return json_response(c, 200, viking_pass_status());
        }
        if (post && !strcmp(url, "/api/v1/viking-pass")) {
            char e[256] = {0};
            int code = viking_pass_action(input, e, sizeof e);
            cJSON *secret = cJSON_GetObjectItemCaseSensitive(input, "pass");
            if (cJSON_IsString(secret)) OPENSSL_cleanse(secret->valuestring, strlen(secret->valuestring));
            cJSON_Delete(input);
            return code == 200 ? json_response(c, 200, viking_pass_status()) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/settings/ntfy")) {
            cJSON_Delete(input);
            return json_response(c, 200, ntfy_status());
        }
        if (post && !strcmp(url, "/api/v1/settings/ntfy")) {
            char e[256] = {0};
            int code = ntfy_configure(input, e, sizeof e);
            cJSON *password = cJSON_GetObjectItemCaseSensitive(input, "password");
            if (cJSON_IsString(password)) OPENSSL_cleanse(password->valuestring, strlen(password->valuestring));
            cJSON_Delete(input);
            if (code == 200) updates_wake();
            return code == 200 ? json_response(c, 200, ntfy_status()) : error(c, (unsigned)code, e);
        }
        if (post && !strcmp(url, "/api/v1/settings/ntfy/test")) {
            char e[256] = {0};
            cJSON_Delete(input);
            int code = ntfy_test(notify_ntfy_test(), e, sizeof e);
            if (code != 200) return error(c, (unsigned)code, e);
            cJSON *o = cJSON_CreateObject();
            cJSON_AddBoolToObject(o, "sent", true);
            return json_response(c, 200, o);
        }
        if (get && !strcmp(url, "/api/v1/browser"))
            return json_response(c, 200, browser_status());
        if (post && !strcmp(url, "/api/v1/browser")) {
            char e[256] = {0};
            int code = browser_action(input, e, sizeof e);
            cJSON_Delete(input);
            return code == 202 ? json_response(c, 202, browser_status()) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/bundles"))
            return json_response(c, 200, bundle_status());
        if (post && !strcmp(url, "/api/v1/bundles")) {
            char e[256] = {0};
            int code = bundle_action(input, e, sizeof e);
            cJSON_Delete(input);
            return code == 202 ? json_response(c, 202, bundle_status()) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/support"))
            return json_response(c, 200, support_status());
        if (get && !strcmp(url, "/api/v1/announcements"))
            return json_response(c, 200, announcements_status());
        if (get && !strcmp(url, "/api/v1/diagnostics"))
            return json_response(c, 200, diagnostics_snapshot());
        if (post && !strcmp(url, "/api/v1/diagnostics/export")) {
            char e[256] = {0};
            cJSON *saved = NULL;
            int code = diagnostics_export(input, &saved, e, sizeof e);
            cJSON_Delete(input);
            return code ? error(c, (unsigned)code, e) : json_response(c, 200, saved);
        }
        if ((get || post) && !strcmp(url, "/api/v1/library")) {
            cJSON_Delete(input);
            return json_response(c, 200, library_snapshot(post));
        }
        if ((get || post) && !strcmp(url, "/api/v1/library/storage")) {
            cJSON_Delete(input);
            return json_response(c, 200, library_storage_snapshot(post));
        }
        if (post && (!strcmp(url, "/api/v1/library/actions") || !strcmp(url, "/api/v1/library/versions"))) {
            const char *action = json_text(input, "action");
            bool version = !strcmp(action, "preview-version") || !strcmp(action, "replace-version") ||
                           !strcmp(action, "cancel-replacement");
            if (version != !strcmp(url, "/api/v1/library/versions")) {
                cJSON_Delete(input); return error(c, 400, "Expected a supported action and its current Library identifiers.");
            }
            char e[256] = {0};
            int code = library_action(input, e, sizeof e);
            cJSON_Delete(input);
            return code == 202 ? json_response(c, 202, library_snapshot(false))
                               : error(c, (unsigned)code, e);
        }
        if ((get || post) && !strcmp(url, "/api/v1/favorites")) {
            char e[256] = {0};
            pthread_mutex_lock(&orbit.mutex);
            int code = post ? favorite_set_locked(input, e, sizeof e) : 200;
            cJSON *o = code == 200 ? favorites_json_locked() : NULL;
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            return o ? json_response(c, 200, o) : error(c, (unsigned)code, e);
        }
        if ((get || post) && !strcmp(url, "/api/v1/filters")) {
            char e[256] = {0};
            pthread_mutex_lock(&orbit.mutex);
            int code = post ? saved_filters_change_locked(input, e, sizeof e) : 200;
            cJSON *o = code == 200 ? saved_filters_json_locked() : NULL;
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            return o ? json_response(c, 200, o) : error(c, (unsigned)code, e);
        }
        if (post && !strcmp(url, "/api/v1/downloads/clear-history")) {
            char e[256] = {0};
            pthread_mutex_lock(&orbit.mutex);
            int code = history_clear_locked(input, e, sizeof e);
            cJSON *o = code == 200 ? jobs_json_locked() : NULL;
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            return o ? json_response(c, 200, o) : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/downloads")) {
            pthread_mutex_lock(&orbit.mutex);
            cJSON *o = jobs_json_locked();
            pthread_mutex_unlock(&orbit.mutex);
            return json_response(c, 200, o);
        }
        if (post && !strcmp(url, "/api/v1/downloads")) {
            const cJSON *delivery = cJSON_GetObjectItemCaseSensitive(input, "delivery");
            if (delivery && !cJSON_IsString(delivery)) {
                cJSON_Delete(input);
                return error(c, 400, "Choose direct or torbox delivery.");
            }
            char e[256] = {0};
            Job *j = NULL;
            pthread_mutex_lock(&orbit.mutex);
            int code = job_create_delivery_locked(json_text(input, "releaseId"),
                                         json_text(input, "storageId"), json_text(input, "delivery"), e, sizeof e, &j);
            cJSON *o = NULL;
            if (code == 201) {
                o = cJSON_CreateObject();
                cJSON_AddStringToObject(o, "id", j->id);
            }
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            return o ? json_response(c, 201, o) : error(c, (unsigned)code, e);
        }
        if (post && !strcmp(url, "/api/v1/catalog/updates")) {
            char e[256] = {0};
            int code =
                !strcmp(json_text(input, "action"), "refresh") ? catalog_refresh(e, sizeof e) : 400;
            cJSON_Delete(input);
            return code == 202 ? json_response(c, 202, catalog_status())
                               : error(c, (unsigned)code, *e ? e : "Expected refresh action.");
        }
        if (get && !strcmp(url, "/api/v1/updates"))
            return json_response(c, 200, updates_status());
        if (post && !strcmp(url, "/api/v1/updates")) {
            char e[256] = {0};
            int code = updates_action(input, e, sizeof e);
            cJSON_Delete(input);
            return code == 202 ? json_response(c, 202, updates_status())
                               : error(c, (unsigned)code, e);
        }
        if (get && !strcmp(url, "/api/v1/autoboot"))
            return json_response(c, 200, autoboot_status());
        if (post && (!strcmp(url, "/api/v1/autoboot") || !strcmp(url, "/api/v1/integrations"))) {
            char e[256] = {0};
            const cJSON *enabled = cJSON_GetObjectItemCaseSensitive(input, "enabled");
            int code = !cJSON_IsBool(enabled) ? 400 :
                !strcmp(url, "/api/v1/integrations")
                    ? integration_set(json_text(input, "manager"), cJSON_IsTrue(enabled), e, sizeof e)
                    : autoboot_set(json_text(input, "manager"), cJSON_IsTrue(enabled), e, sizeof e);
            cJSON_Delete(input);
            if (code == 200)
                return json_response(c, 200, autoboot_status());
            return error(c, (unsigned)code, code == 400 ? "Expected manager and enabled." : e);
        }
        if (post && !strncmp(url, "/api/v1/downloads/", 18)) {
            char id[24] = {0}, action[24] = {0}, trailing;
            int parsed = sscanf(url + 18, "%23[^/]/%23[^/]%c", id, action, &trailing);
            if (parsed != 2) {
                cJSON_Delete(input);
                return error(c, 404, "Unknown download action.");
            }
            char e[256] = {0};
            if (!strncmp(action, "install-", 8) || !strncmp(action, "check-", 6) ||
                !strcmp(action, "scan-library") || !strcmp(action, "check-packages")) {
                cJSON_Delete(input);
                pthread_mutex_lock(&orbit.mutex);
                Job *job = job_find(id);
                bool complete = job && !strcmp(job->status, "complete");
                if (complete) packages_completed(job, id, job->output[0] ? job->output : job->filename, false);
                pthread_mutex_unlock(&orbit.mutex);
                if (!complete) return error(c, 409, "Finish downloading before installing or scanning the game.");
                int code = packages_download_action(id, action, e, sizeof e);
                if (code != 202) return error(c, (unsigned)code, e);
                pthread_mutex_lock(&orbit.mutex); cJSON *jobs = jobs_json_locked(); pthread_mutex_unlock(&orbit.mutex);
                return json_response(c, 200, jobs);
            }
            if (!strcmp(action, "replace-link")) {
                int code = links_replace_request(id, input, e, sizeof e);
                cJSON_Delete(input);
                return code == 202 ? json_response(c, 202, links_status()) : error(c, (unsigned)code, e);
            }
            if (!strcmp(action, "refresh-link")) {
                cJSON_Delete(input);
                input = cJSON_CreateObject();
                cJSON_AddStringToObject(input, "action", "refresh");
                cJSON_AddStringToObject(input, "jobId", id);
                int code = browser_action(input, e, sizeof e);
                cJSON_Delete(input);
                if (code != 202) return error(c, (unsigned)code, e);
                pthread_mutex_lock(&orbit.mutex);
                cJSON *jobs = jobs_json_locked();
                pthread_mutex_unlock(&orbit.mutex);
                return json_response(c, 200, jobs);
            }
            pthread_mutex_lock(&orbit.mutex);
            Job *j = job_find(id);
            int code =
                j ? !strcmp(action, "archive-password") ? job_password_locked(j, json_text(input, "password"), e, sizeof e) : job_action_locked(
                        j, action,
                        cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(input, "deletePartial")), e,
                        sizeof e)
                  : 404;
            cJSON *o = code == 200 ? jobs_json_locked() : NULL;
            pthread_mutex_unlock(&orbit.mutex);
            cJSON_Delete(input);
            return o ? json_response(c, 200, o)
                     : error(c, (unsigned)code, j ? e : "Unknown download.");
        }
        cJSON_Delete(input);
        return error(c, 404, "Unknown endpoint.");
    }
    cJSON_Delete(input);
    if (!get)
        return error(c, 405, "Method not supported.");
    const char *path = !strcmp(url, "/") ? "/index.html" : url;
    for (size_t i = 0; i < sizeof assets / sizeof assets[0]; i++)
        if (!strcmp(path, assets[i].path))
            return asset_response(c, &assets[i]);
    return error(c, 404, "Not found.");
}
static enum MHD_Result handle(void *cls, struct MHD_Connection *c, const char *url,
                              const char *method, const char *version, const char *data,
                              size_t *size, void **con_cls) {
    (void)cls;
    (void)version;
    if (!*con_cls) {
        Request *r = calloc(1, sizeof *r);
        if (!r) return MHD_NO;
        r->limit = 4096;
        if (!strcmp(url,"/api/v1/receive/chunk") && authorized(c) && large_requests < 2) {
            r->large = true; large_requests++; r->limit = ORBIT_RECEIVE_CHUNK;
        } else if (!strcmp(url, "/api/v1/links") && authorized(c)) {
            r->limit = ORBIT_LINKS_BODY; /* Up to 20 pasted links. */
        } else if (!strcmp(url, "/api/v1/space") && authorized(c)) {
            r->limit = SPACE_BODY; /* Up to 128 items to delete. */
        }
        r->body = malloc(r->limit + 1);
        if (!r->body) { if(r->large)large_requests--; free(r); return MHD_NO; }
        r->body[0] = 0; *con_cls = r; return MHD_YES;
    }
    Request *r = *con_cls;
    if (*size) {
        if (*size > r->limit - r->length)
            r->too_large = true;
        else {
            memcpy(r->body + r->length, data, *size);
            r->length += *size;
            r->body[r->length] = 0;
        }
        *size = 0;
        return MHD_YES;
    }
    if (r->too_large)
        return error(c, 413, "Request body is too large.");
    const bool mutation = !strcmp(method, "POST") || !strcmp(method, "PATCH") || !strcmp(method, "DELETE");
    if (mutation && !power_request_begin()) return error(c, 503, "Orbit is stopping.");
    enum MHD_Result result = route(c, url, method, r);
    if (mutation) power_request_end();
    return result;
}
static void completed(void *cls, struct MHD_Connection *c, void **con_cls,
                      enum MHD_RequestTerminationCode reason) {
    (void)cls;
    (void)c;
    (void)reason;
    Request *r = *con_cls;
    if (r) { if(r->body){OPENSSL_cleanse(r->body,r->length);free(r->body);} if(r->large)large_requests--; }
    free(r);
    *con_cls = NULL;
}
/* Accepted connections inherit the listener's receive buffer, which bounds
 * the TCP window a computer can fill before waiting for an acknowledgement.
 * The console's 64 KiB default limits Orbit Zero uploads to 64 KiB per round
 * trip. Ask for more and let the OS decide the cap: the console grants a
 * 1 MiB request as 512 KiB. A refused size falls back; nothing is reduced.
 * Desktop builds keep the host's automatic tuning. */
static void listener_tune(struct MHD_Daemon *d) {
    const union MHD_DaemonInfo *info = MHD_get_daemon_info(d, MHD_DAEMON_INFO_LISTEN_FD);
    if (!info || info->listen_fd == MHD_INVALID_SOCKET) return;
    int fd = info->listen_fd, original = 0, actual = 0;
    socklen_t length = sizeof original;
    if (getsockopt(fd, SOL_SOCKET, SO_RCVBUF, &original, &length)) return;
#if !defined(ORBIT_DESKTOP) || defined(ORBIT_TEST)
    for (int size = 2 * 1024 * 1024; size >= 256 * 1024 && size > original; size /= 2)
        if (!setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &size, sizeof size)) break;
#endif
    length = sizeof actual;
    atomic_store(&listener_receive_buffer,
                 getsockopt(fd, SOL_SOCKET, SO_RCVBUF, &actual, &length) ? original : actual);
}
/* One owner drives and rebuilds the HTTP daemon. An internal MHD thread can
 * survive a lost listener without reopening it; stopping that thread also
 * depends on its old wake socket. External polling gives us a bounded wait
 * and lets the same owner tear down stale connections before rebinding. */
static struct MHD_Daemon *listen_start(void) {
    struct sockaddr_in bind_address = {0};
    bind_address.sin_family = AF_INET;
    bind_address.sin_port = htons((uint16_t)orbit.port);
    bind_address.sin_addr.s_addr =
        htonl(orbit.desktop && !orbit.listen_all ? INADDR_LOOPBACK : INADDR_ANY);
    struct MHD_Daemon *d = MHD_start_daemon(
        MHD_NO_FLAG, (uint16_t)orbit.port, NULL, NULL, handle, NULL,
        MHD_OPTION_SOCK_ADDR, &bind_address, MHD_OPTION_CONNECTION_LIMIT, 32U,
        MHD_OPTION_CONNECTION_TIMEOUT, 15U, MHD_OPTION_CONNECTION_MEMORY_LIMIT, (size_t)32768,
        MHD_OPTION_NOTIFY_COMPLETED, completed, NULL, MHD_OPTION_END);
    if (d) listener_tune(d);
    return d;
}
static bool listener_address(int fd) {
    struct sockaddr_in address = {0};
    socklen_t size = sizeof address;
    return getsockname(fd, (struct sockaddr *)&address, &size) == 0 &&
           address.sin_family == AF_INET && address.sin_port == htons((uint16_t)orbit.port) &&
           address.sin_addr.s_addr ==
               htonl(orbit.desktop && !orbit.listen_all ? INADDR_LOOPBACK : INADDR_ANY);
}
static bool listener_valid(void) {
    const union MHD_DaemonInfo *info =
        MHD_get_daemon_info(daemon_handle, MHD_DAEMON_INFO_LISTEN_FD);
    if (!info || info->listen_fd == MHD_INVALID_SOCKET)
        return false;
    int listening = 0;
    socklen_t size = sizeof listening;
    if (getsockopt(info->listen_fd, SOL_SOCKET, SO_ACCEPTCONN, &listening, &size) == 0)
        return listening && listener_address(info->listen_fd);
    /* Darwin does not implement SO_ACCEPTCONN. The binding and the loopback
     * handshake still check the daemon's listener on that host. */
    return errno == ENOPROTOOPT && listener_address(info->listen_fd);
}
/* A stale socket may still report SO_ACCEPTCONN after the network stack resets.
 * Test the kernel's loopback handshake, not an HTTP response: a busy route or
 * slow disk must not be mistaken for listener loss. Resource exhaustion and a
 * full backlog are inconclusive; only a refused connection counts as dead. */
static bool listener_refused(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return false;
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) {
        close(fd);
        return false;
    }
    struct sockaddr_in address = {0};
    address.sin_family = AF_INET;
    address.sin_port = htons((uint16_t)orbit.port);
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int result = connect(fd, (const struct sockaddr *)&address, sizeof address);
    int error = result == 0 ? 0 : errno;
    if (error == EINPROGRESS || error == EWOULDBLOCK) {
        struct pollfd event = {.fd = fd, .events = POLLOUT};
        socklen_t size = sizeof error;
        error = 0;
        if (poll(&event, 1, 50) > 0 &&
            getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size) != 0)
            error = 0;
    }
    close(fd);
    return error == ECONNREFUSED;
}
static void listen_stop(void) {
    if (!daemon_handle) return;
    /* Detach the listener first: MHD aborts if it closes an already-invalid
     * listen FD. Never close a descriptor that now refers to another file. */
    int fd = MHD_quiesce_daemon(daemon_handle);
    MHD_stop_daemon(daemon_handle);
    daemon_handle = NULL;
    if (fd != MHD_INVALID_SOCKET && listener_address(fd)) close(fd);
}
static void retry_wait(unsigned milliseconds) {
    while (milliseconds && !atomic_load(&api_stopping)) {
        unsigned step = milliseconds < 100 ? milliseconds : 100;
        struct timespec delay = {.tv_nsec = (long)step * 1000000};
        nanosleep(&delay, NULL);
        milliseconds -= step;
    }
}
static void *api_worker(void *unused) {
    (void)unused;
    time_t next_check = 0;
    unsigned refused = 0, retry_ms = 500;
    bool recovering = false;
    while (!atomic_load(&api_stopping)) {
        if (!daemon_handle) {
            retry_wait(retry_ms);
            if (atomic_load(&api_stopping)) break;
            daemon_handle = listen_start();
            if (!daemon_handle) {
                retry_ms = retry_ms < 8000 ? retry_ms * 2 : 8000;
                continue;
            }
            retry_ms = 500;
            refused = 0;
            next_check = 0;
        }
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        bool healthy = true;
        if (now.tv_sec >= next_check) {
            next_check = now.tv_sec + 2;
            healthy = listener_valid();
            if (healthy) {
                refused = listener_refused() ? refused + 1 : 0;
                healthy = refused < 3;
            }
        }
        if (healthy && MHD_run_wait(daemon_handle, 250) == MHD_YES) {
            if (recovering) {
                diagnostics_stage("listener-recovery", "ok", 0);
                recovering = false;
            }
            continue;
        }
        if (!recovering) diagnostics_stage("listener-recovery", "started", 0);
        recovering = true;
        listen_stop();
    }
    listen_stop();
    return NULL;
}
int api_start(void) {
    if (api_thread_started) return -1;
    daemon_handle = listen_start();
    if (!daemon_handle) return -1;
    atomic_store(&api_stopping, false);
    pthread_attr_t attr;
    if (pthread_attr_init(&attr)) {
        listen_stop();
        return -1;
    }
    int result = pthread_attr_setstacksize(&attr, ORBIT_THREAD_STACK);
    if (!result) result = pthread_create(&api_thread, &attr, api_worker, NULL);
    pthread_attr_destroy(&attr);
    if (result) {
        listen_stop();
        return -1;
    }
    api_thread_started = true;
    return 0;
}
void api_stop(void) {
    if (!api_thread_started) return;
    atomic_store(&api_stopping, true);
    pthread_join(api_thread, NULL);
    api_thread_started = false;
    catalog_view_clear();
    announcements_stop();
}
