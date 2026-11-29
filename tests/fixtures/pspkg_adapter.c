#include "pspkg.h"
#include <stdlib.h>

/* Keep the native PspkgLink layout private to the C implementation. */
PspkgLink *fixture_links_new(void) { return calloc(PSPKG_LINK_LIMIT, sizeof(PspkgLink)); }
void fixture_links_free(PspkgLink *links) { free(links); }

void fixture_scan_links(const unsigned char *data, size_t size, const char *platform,
                        const char *game, PspkgLink *links, size_t *count) {
    pspkg_scan_links(data, size, platform, game, links, count, PSPKG_LINK_LIMIT);
}

const char *fixture_link_url(const PspkgLink *links, size_t index) { return links[index].url; }
const char *fixture_link_id(const PspkgLink *links, size_t index) { return links[index].link_id; }
