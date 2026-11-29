#ifndef ORBIT_CATALOG_ARCHIVE_H
#define ORBIT_CATALOG_ARCHIVE_H

#include "orbit.h"

#define CATALOG_ARCHIVE_SOURCE "protobuf"
#define CATALOG_ARCHIVE_FILE_COUNT 5
#define CATALOG_ARCHIVE_MANIFEST_MAX (256U * 1024U)
#define CATALOG_ARCHIVE_COMPRESSED_MAX (8U * 1024U * 1024U)

typedef struct {
    const unsigned char *data;
    size_t size;
} CatalogArchiveFile;

typedef struct CatalogArchive CatalogArchive;
typedef struct {
    unsigned revision;
    unsigned probe_count;
    char source_hash[65];
    size_t rows[4], links[2], pspkg_indexes;
    struct {
        size_t size;
        unsigned char hash[32];
    } files[4];
} CatalogArchiveManifest;

extern const char *const catalog_archive_filenames[CATALOG_ARCHIVE_FILE_COUNT];
bool catalog_archive_manifest(CatalogArchiveFile raw, CatalogArchiveManifest *manifest);
CatalogArchive *catalog_archive_decode(const CatalogArchiveFile files[CATALOG_ARCHIVE_FILE_COUNT],
                                      const CatalogArchiveManifest *manifest);
void catalog_archive_free(CatalogArchive *archive);
CatalogArchive *catalog_archive_replace_locked(CatalogArchive *archive);
bool catalog_archive_matches_locked(const CatalogArchiveManifest *manifest);
size_t catalog_archive_count_locked(bool addons);
const char *catalog_archive_rows_locked(bool addons, size_t *length);
cJSON *catalog_archive_page_locked(const char *ids);
bool catalog_archive_detail_locked(cJSON *detail, const Release *selected);
const cJSON *catalog_archive_game_for_title_locked(const char *title_id);
const cJSON *catalog_archive_game_locked(const char *game_id);
const cJSON *catalog_pspkg_indices_locked(const Release *selected);
/* Materializes a projected archive row into caller-owned storage. */
bool catalog_archive_find_locked(const char *release_id, Release *out);

bool catalog_archive_identifier(const char *id);
void catalog_archive_release_id(Release *release);
bool catalog_archive_route(Release *release, const char *url, const char *filename,
                           const char *extension, uint64_t size, bool estimate);

#endif
