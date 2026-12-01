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
#include "power.h"
#include "history.h"
#include "bundle.h"
#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <microhttpd.h>
#include <net/if.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

extern int orbit_http_handle(void *, const char *, const char *, const char *, size_t *, void **,
                             size_t, size_t, size_t);
extern void orbit_http_completed(void **);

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
int orbit_http_buffer(struct MHD_Connection *c, unsigned code, const unsigned char *data, size_t size,
                       const char *mime, const char *cache, bool vary, bool gzip,
                       MHD_ContentReaderFreeCallback release, void *owner) {
    struct MHD_Response *r = release
        ? MHD_create_response_from_buffer_with_free_callback_cls(size, (void *)data, release, owner)
        : MHD_create_response_from_buffer_static(size, data);
    if (!r) {
        if (release) release(owner);
        return MHD_NO;
    }
    if (vary) MHD_add_response_header(r, "Vary", "Accept-Encoding");
    if (gzip) MHD_add_response_header(r, "Content-Encoding", "gzip");
    return send_response(c, code, r, mime, cache);
}

bool orbit_http_local_peer(struct MHD_Connection *c) {
    const union MHD_ConnectionInfo *i =
        MHD_get_connection_info(c, MHD_CONNECTION_INFO_CLIENT_ADDRESS);
    if (!i || !i->client_addr || i->client_addr->sa_family != AF_INET)
        return false;
    const struct sockaddr_in *a = (const struct sockaddr_in *)i->client_addr;
    return (ntohl(a->sin_addr.s_addr) >> 24) == 127;
}

static bool lan_ipv4(uint32_t address) {
    uint32_t first = address >> 24;
    uint32_t second = (address >> 16) & 0xff;
    return first == 10 || (first == 172 && second >= 16 && second <= 31) ||
           (first == 192 && second == 168) || (first == 169 && second == 254);
}

bool orbit_http_lan_peer(struct MHD_Connection *c) {
    /* Match the accepted socket's interface, using the actual peer and netmask. */
    const union MHD_ConnectionInfo *client =
        MHD_get_connection_info(c, MHD_CONNECTION_INFO_CLIENT_ADDRESS);
    if (!client || !client->client_addr || client->client_addr->sa_family != AF_INET)
        return false;
    uint32_t peer = ntohl(((const struct sockaddr_in *)client->client_addr)->sin_addr.s_addr);
    if (!lan_ipv4(peer)) return false;

    const union MHD_ConnectionInfo *socket =
        MHD_get_connection_info(c, MHD_CONNECTION_INFO_CONNECTION_FD);
    struct sockaddr_in local = {0};
    socklen_t size = sizeof local;
    if (!socket || getsockname(socket->connect_fd, (struct sockaddr *)&local, &size) != 0 ||
        local.sin_family != AF_INET || !lan_ipv4(ntohl(local.sin_addr.s_addr)))
        return false;

    struct ifaddrs *interfaces;
    if (getifaddrs(&interfaces) != 0) return false;
    bool direct = false;
    for (const struct ifaddrs *iface = interfaces; iface; iface = iface->ifa_next) {
        if (!(iface->ifa_flags & IFF_UP) || (iface->ifa_flags & IFF_POINTOPOINT) ||
            !iface->ifa_addr || !iface->ifa_netmask || iface->ifa_addr->sa_family != AF_INET)
            continue;
        const struct sockaddr_in *address = (const struct sockaddr_in *)iface->ifa_addr;
        const struct sockaddr_in *netmask = (const struct sockaddr_in *)iface->ifa_netmask;
        if (address->sin_addr.s_addr != local.sin_addr.s_addr) continue;
        uint32_t mask = ntohl(netmask->sin_addr.s_addr);
        if (mask && (peer & mask) == (ntohl(address->sin_addr.s_addr) & mask)) {
            direct = true;
            break;
        }
    }
    freeifaddrs(interfaces);
    return direct;
}
typedef struct {
    char (*tokens)[65];
    time_t *used;
    size_t *count, capacity;
    const char *code;
    unsigned *failures;
    time_t *locked_until, *notify_after;
} OrbitPairing;

OrbitPairing orbit_http_pairing_state(void) {
    return (OrbitPairing){orbit.tokens, orbit.token_used, &orbit.token_count,
                         sizeof orbit.tokens / sizeof *orbit.tokens, orbit.pair_code,
                         &orbit.pair_failures, &orbit.pair_locked_until, &orbit.pair_notify_after};
}

void orbit_http_peer_ipv4(struct MHD_Connection *c, char *peer, size_t cap) {
    const union MHD_ConnectionInfo *info = MHD_get_connection_info(c, MHD_CONNECTION_INFO_CLIENT_ADDRESS);
    if (info && info->client_addr && info->client_addr->sa_family == AF_INET)
        inet_ntop(AF_INET, &((const struct sockaddr_in *)info->client_addr)->sin_addr, peer, (socklen_t)cap);
}

const char *orbit_http_value(struct MHD_Connection *c, bool query, const char *name) {
    return MHD_lookup_connection_value(c, query ? MHD_GET_ARGUMENT_KIND : MHD_HEADER_KIND, name);
}

int orbit_http_file_unsatisfied(struct MHD_Connection *c, const char *range) {
    struct MHD_Response *r = MHD_create_response_from_buffer(0, (void *)"", MHD_RESPMEM_PERSISTENT);
    if (!r) return MHD_NO;
    MHD_add_response_header(r, "Content-Range", range);
    enum MHD_Result result = MHD_queue_response(c, 416, r);
    MHD_destroy_response(r);
    return result;
}

int orbit_http_file_stream(struct MHD_Connection *c, uint64_t length, void *file,
                           MHD_ContentReaderCallback read, MHD_ContentReaderFreeCallback close,
                           const char *disposition, const char *range) {
    /* The SDK's sendfile path truncates responses. Use the bounded reader. */
    struct MHD_Response *r = MHD_create_response_from_callback(length, 64 * 1024, read, file, close);
    if (!r) { close(file); return MHD_NO; }
    MHD_add_response_header(r, "Content-Type", "application/octet-stream");
    MHD_add_response_header(r, "Content-Disposition", disposition);
    MHD_add_response_header(r, "Accept-Ranges", "bytes");
    MHD_add_response_header(r, "X-Content-Type-Options", "nosniff");
    MHD_add_response_header(r, "Referrer-Policy", "no-referrer");
    MHD_add_response_header(r, "Cache-Control", "no-store");
    MHD_add_response_header(r, "Content-Security-Policy", "default-src 'none'; frame-ancestors 'none'");
    if (range) MHD_add_response_header(r, "Content-Range", range);
    enum MHD_Result result = MHD_queue_response(c, range ? 206 : 200, r);
    MHD_destroy_response(r);
    return result;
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
bool orbit_http_download_complete(const char *id) {
    Job *job = job_find(id);
    if (!job || strcmp(job->status, "complete")) return false;
    packages_completed(job, id, job->output[0] ? job->output : job->filename, false);
    return true;
}

const char *orbit_http_download_id(const Job *job) { return job->id; }

struct OrbitHttpSystemState {
    const char *instance_id, *preferred_storage, *history_files;
    const char *launcher_status, *launcher_error, *registration_method;
    uint32_t firmware;
    unsigned catalogue_revision;
    int port;
    bool state_healthy, startup_complete, desktop;
};

struct OrbitHttpSystemState orbit_http_system_state_locked(void) {
    return (struct OrbitHttpSystemState){
        .instance_id = orbit.instance_id,
        .preferred_storage = orbit.preferred_storage,
        .history_files = orbit.history_files,
        .launcher_status = orbit.launcher_status,
        .launcher_error = orbit.launcher_error,
        .registration_method = orbit.launcher_registration_method,
        .firmware = orbit.firmware,
        .catalogue_revision = orbit.catalog_revision,
        .port = orbit.port,
        .state_healthy = !orbit.state_failed,
        .startup_complete = orbit.startup_complete,
        .desktop = orbit.desktop,
    };
}

struct OrbitHttpRequestHeaders {
    const char *host, *origin, *site, *media;
    unsigned hosts, origins, sites, port;
};
struct OrbitHttpRequestHeaders orbit_http_request_headers(struct MHD_Connection *c) {
    AuthorityHeaders authority = {0};
    MHD_get_connection_values(c, MHD_HEADER_KIND, authority_header, &authority);
    return (struct OrbitHttpRequestHeaders){
        MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Host"),
        MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Origin"),
        MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Sec-Fetch-Site"),
        MHD_lookup_connection_value(c, MHD_HEADER_KIND, "Content-Type"),
        authority.host, authority.origin, authority.site, (unsigned)orbit.port,
    };
}

struct OrbitHttpAssets {
    const struct orbit_asset *assets;
    size_t count;
};

struct OrbitHttpAssets orbit_http_assets(void) {
    return (struct OrbitHttpAssets){assets, sizeof assets / sizeof assets[0]};
}

static enum MHD_Result handle(void *cls, struct MHD_Connection *c, const char *url,
                              const char *method, const char *version, const char *data,
                              size_t *size, void **con_cls) {
    (void)cls;
    (void)version;
    return orbit_http_handle(c, url, method, data, size, con_cls,
                             ORBIT_RECEIVE_CHUNK, ORBIT_LINKS_BODY, SPACE_BODY);
}
static void completed(void *cls, struct MHD_Connection *c, void **con_cls,
                      enum MHD_RequestTerminationCode reason) {
    (void)cls;
    (void)c;
    (void)reason;
    orbit_http_completed(con_cls);
}
bool orbit_http_bind_local(void) { return orbit.desktop && !orbit.listen_all; }
unsigned orbit_http_bind_port(void) { return (uint16_t)orbit.port; }
bool orbit_http_tune_receive_buffer(void) {
#if !defined(ORBIT_DESKTOP) || defined(ORBIT_TEST)
    return true;
#else
    return false;
#endif
}

bool orbit_http_fixture_drop_listener(void) {
#ifdef ORBIT_TEST
    return getenv("ORBIT_TEST_HTTP_DROP_LISTENER") != NULL;
#else
    return false;
#endif
}

/* libmicrohttpd's variadic startup and version-specific FD extraction. */
struct MHD_Daemon *orbit_http_daemon_open(uint16_t port, bool loopback) {
    struct sockaddr_in bind_address = {0};
    bind_address.sin_family = AF_INET;
    bind_address.sin_port = htons(port);
    bind_address.sin_addr.s_addr = htonl(loopback ? INADDR_LOOPBACK : INADDR_ANY);
    return MHD_start_daemon(
        MHD_NO_FLAG, port, NULL, NULL, handle, NULL,
        MHD_OPTION_SOCK_ADDR, &bind_address, MHD_OPTION_CONNECTION_LIMIT, 32U,
        MHD_OPTION_CONNECTION_TIMEOUT, 15U, MHD_OPTION_CONNECTION_MEMORY_LIMIT, (size_t)32768,
        MHD_OPTION_NOTIFY_COMPLETED, completed, NULL, MHD_OPTION_END);
}

int orbit_http_daemon_fd(struct MHD_Daemon *daemon) {
    const union MHD_DaemonInfo *info = MHD_get_daemon_info(daemon, MHD_DAEMON_INFO_LISTEN_FD);
    return info && info->listen_fd != MHD_INVALID_SOCKET ? info->listen_fd : -1;
}

bool orbit_http_daemon_poll(struct MHD_Daemon *daemon) { return MHD_run_wait(daemon, 250) == MHD_YES; }

int orbit_http_daemon_detach(struct MHD_Daemon *daemon) {
    int fd = MHD_quiesce_daemon(daemon);
    MHD_stop_daemon(daemon);
    return fd == MHD_INVALID_SOCKET ? -1 : fd;
}
