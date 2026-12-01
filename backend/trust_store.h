#ifndef ORBIT_TRUST_STORE_H
#define ORBIT_TRUST_STORE_H
#include <curl/curl.h>

extern const struct curl_blob orbit_ca_blob;

/* Callers own their protocol, redirect and socket policies. */
static inline void orbit_curl_set_trust(CURL *curl) {
    curl_easy_setopt(curl, CURLOPT_CAINFO_BLOB, &orbit_ca_blob);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 1L);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, 2L);
}
#endif
