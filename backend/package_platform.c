/* libcurl's variadic options stay behind fixed-arity wrappers. */
#include "packages.h"
#include <curl/curl.h>

extern size_t orbit_package_collect_range(char *, size_t, size_t, void *);

CURL *orbit_package_open_range(long connect, long timeout) {
    CURL *curl = curl_easy_init();
    if (!curl) return NULL;
    curl_easy_setopt(curl, CURLOPT_PROXY, "");
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 0L);
    curl_easy_setopt(curl, CURLOPT_PROTOCOLS_STR, "http");
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, connect);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, timeout);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, orbit_package_collect_range);
    return curl;
}

const char *orbit_package_read_range(CURL *curl, const char *url, const char *requested, void *range) {
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_RANGE, requested);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, range);
    long status = 0;
    CURLcode rc = curl_easy_perform(curl);
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    struct curl_header *header = NULL;
    if (rc != CURLE_OK || status != 206 ||
        curl_easy_header(curl, "Content-Range", 0, CURLH_HEADER, -1, &header) != CURLHE_OK)
        return NULL;
    return header->value;
}
