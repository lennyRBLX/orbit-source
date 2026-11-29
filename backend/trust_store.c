#include "trust_store.h"
#include "ca.h"

/* Every easy handle borrows the same immutable certificate bundle. */
const struct curl_blob orbit_ca_blob = {(void *)orbit_ca, sizeof orbit_ca - 1, CURL_BLOB_NOCOPY};
