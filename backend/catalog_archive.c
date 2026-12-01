#include "catalog_archive.h"
#include "catalog_view.h"

void orbit_catalog_set_revision(unsigned revision) {
    orbit.catalog_revision = revision;
    if (revision)
        favorites_reconcile_catalogue_locked();
    catalog_replaced_locked();
}
