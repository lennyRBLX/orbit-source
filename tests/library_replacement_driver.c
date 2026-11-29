/* Host adapters for the queue store, metadata cache and install receipts. */
#include "library_replacement.h"
#include "catalog_archive.h"
#include "library_versions.h"
#include "files.h"
#include "remote_sources.h"
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

Orbit orbit = {.mutex = PTHREAD_MUTEX_INITIALIZER, .changed = PTHREAD_COND_INITIALIZER};
static bool connected = true, reject_save;
static unsigned metadata_requests, writes;
static char cached_filename[160];
static Job saved;
static cJSON *receipt;
static Release catalog_release;
static struct stat pinned_stat;

void copy_text(char *out, size_t cap, const char *in) { snprintf(out, cap, "%s", in); }
const char *json_text(const cJSON *o, const char *k) {
    const cJSON *v = cJSON_GetObjectItemCaseSensitive(o, k);
    return cJSON_IsString(v) ? v->valuestring : "";
}
int state_save_locked(void) {
    if (reject_save) return -1;
    saved = orbit.jobs[0];
    writes++;
    return 0;
}
bool source_enabled_locked(const Release *r) { return strcmp(r->source, "disabled") != 0; }
bool remote_link_missing_locked(const Release *r) { (void)r; return false; }
const char *remote_library_filename_locked(const Release *r, bool request) {
    (void)r;
    metadata_requests += request;
    return cached_filename;
}
const cJSON *catalog_archive_game_for_title_locked(const char *id) { (void)id; return NULL; }
bool catalog_archive_detail_locked(cJSON *detail, const Release *selected) {
    (void)detail; (void)selected; return true;
}
Release *release_find_into_locked(const char *id, Release *out) { (void)id; (void)out; return NULL; }
bool storage_matches(const Job *j) { (void)j; return connected; }
Job *job_find(const char *id) { return !strcmp(orbit.jobs[0].id, id) ? &orbit.jobs[0] : NULL; }
bool packages_registered_source(const char *id, const char *path) {
    (void)id; return *path && !strcmp(path, json_text(receipt, "path"));
}
cJSON *packages_for_download(const char *id) { (void)id; return cJSON_Duplicate(receipt, true); }
bool orbit_is_stopping(void) { return false; }
bool history_stopping(void) { return false; }
void storage_hold_left(int which, uint64_t left) { (void)which; (void)left; }

static Release release_from_json(const cJSON *value) {
    Release r = {0};
#define RELEASE_FIELD(name) copy_text(r.name, sizeof r.name, json_text(value, #name))
    RELEASE_FIELD(id); RELEASE_FIELD(title); RELEASE_FIELD(title_id); RELEASE_FIELD(platform);
    RELEASE_FIELD(format); RELEASE_FIELD(filename); RELEASE_FIELD(remote_edition);
    RELEASE_FIELD(remote_version); RELEASE_FIELD(remote_label);
#undef RELEASE_FIELD
    return r;
}

static bool set_job(const cJSON *request) {
    Job *job = &orbit.jobs[0];
    memset(job, 0, sizeof *job);
    orbit.job_count = 1;
    job->release = release_from_json(cJSON_GetObjectItemCaseSensitive(request, "release"));
    copy_text(job->id, sizeof job->id, json_text(request, "id"));
    copy_text(job->status, sizeof job->status, json_text(request, "status"));
    job->auto_install = cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "autoInstall"));
    struct LibraryReplacement *p = &job->replacement;
    copy_text(p->phase, sizeof p->phase, json_text(request, "phase"));
    copy_text(p->path, sizeof p->path, json_text(request, "path"));
    copy_text(p->from, sizeof p->from, json_text(request, "from"));
    copy_text(p->target, sizeof p->target, json_text(request, "target"));
    copy_text(p->edition, sizeof p->edition, json_text(request, "edition"));
    p->native = cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "native"));
    return library_pin_parent(p);
}

static void configure(const cJSON *request) {
    const cJSON *value;
    if ((value = cJSON_GetObjectItemCaseSensitive(request, "catalog"))) {
        catalog_release = release_from_json(value);
        orbit.releases = &catalog_release;
        orbit.release_count = 1;
    }
    if (cJSON_IsString(value = cJSON_GetObjectItemCaseSensitive(request, "cachedFilename")))
        copy_text(cached_filename, sizeof cached_filename, cJSON_GetStringValue(value));
    if ((value = cJSON_GetObjectItemCaseSensitive(request, "connected"))) connected = cJSON_IsTrue(value);
    if ((value = cJSON_GetObjectItemCaseSensitive(request, "rejectSave"))) reject_save = cJSON_IsTrue(value);
    if ((value = cJSON_GetObjectItemCaseSensitive(request, "receipt"))) {
        cJSON_Delete(receipt);
        receipt = cJSON_Duplicate(value, true);
    }
}

static cJSON *snapshot(void) {
    const Job *job = &orbit.jobs[0];
    cJSON *out = cJSON_CreateObject();
    cJSON_AddStringToObject(out, "phase", job->replacement.phase);
    cJSON_AddStringToObject(out, "status", job->status);
    cJSON_AddBoolToObject(out, "autoInstall", job->auto_install);
    cJSON_AddNumberToObject(out, "jobCount", orbit.job_count);
    cJSON_AddNumberToObject(out, "metadataRequests", metadata_requests);
    cJSON_AddNumberToObject(out, "writes", writes);
    return out;
}

static cJSON *call(cJSON *request, int parent) {
    const char *op = json_text(request, "op");
    cJSON *games = cJSON_GetObjectItemCaseSensitive(request, "games");
    char error[256] = "";
    if (!strcmp(op, "match")) {
        char version[32];
        Release r = release_from_json(cJSON_GetObjectItemCaseSensitive(request, "release"));
        return library_build_version(cJSON_GetArrayItem(games, 0), &r, version)
            ? cJSON_CreateString(version) : cJSON_CreateNull();
    }
    if (!strcmp(op, "compare")) return cJSON_CreateNumber(pspkg_compare_versions(json_text(request, "a"), json_text(request, "b")));
    if (!strcmp(op, "choices")) {
        library_version_choices(games, cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "requestMetadata")));
        return cJSON_DetachItemViaPointer(request, games);
    }
    if (!strcmp(op, "configure")) configure(request);
    else if (!strcmp(op, "set-job")) return cJSON_CreateBool(set_job(request));
    else if (!strcmp(op, "status")) copy_text(orbit.jobs[0].status, sizeof orbit.jobs[0].status, json_text(request, "status"));
    else if (!strcmp(op, "save")) return cJSON_CreateNumber(state_save_locked());
    else if (!strcmp(op, "reload")) orbit.jobs[0] = saved;
    else if (!strcmp(op, "cancel")) return cJSON_CreateNumber(library_cancel_replacement(json_text(request, "id"), error, sizeof error));
    else if (!strcmp(op, "pin-source")) return cJSON_CreateNumber(fstatat(parent, json_text(request, "name"), &pinned_stat, AT_SYMLINK_NOFOLLOW));
    else if (!strcmp(op, "source-shared"))
        return cJSON_CreateBool(library_source_shared(cJSON_GetArrayItem(games, 0), games,
            cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "uniqueTitle")), &pinned_stat));
    else if (!strcmp(op, "remove")) return cJSON_CreateNumber(files_remove_game_at(parent, json_text(request, "name"), &pinned_stat, error, sizeof error));
    else if (!strcmp(op, "reconcile")) library_reconcile_replacement(games);
    else if (strcmp(op, "snapshot")) return NULL;
    return snapshot();
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    int parent = open(argv[1], O_RDONLY | O_DIRECTORY);
    if (parent < 0) { perror(argv[1]); return 2; }
    char *line = NULL;
    size_t capacity = 0;
    while (getline(&line, &capacity, stdin) >= 0) {
        cJSON *request = cJSON_Parse(line);
        cJSON *answer = request ? call(request, parent) : NULL;
        char *out = cJSON_PrintUnformatted(answer);
        cJSON_Delete(answer);
        cJSON_Delete(request);
        if (!out) { fprintf(stderr, "Invalid library fixture request: %s", line); return 2; }
        puts(out);
        fflush(stdout);
        free(out);
    }
    free(line);
    cJSON_Delete(receipt);
    close(parent);
    return ferror(stdin) ? 2 : 0;
}
