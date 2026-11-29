/* Disposable host fixtures. The queue store, provider cache and install receipt
 * are test doubles. Matching, removal and recovery use the service functions. */
#include "library_replacement.h"
#include "library_versions.h"
#include "files.h"
#include "remote_sources.h"
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

Orbit orbit = {.mutex = PTHREAD_MUTEX_INITIALIZER, .changed = PTHREAD_COND_INITIALIZER};
static bool online = true, connected = true, reject_save;
static unsigned metadata_requests, writes;
static Job saved;
static cJSON *receipt;

void copy_text(char *out, size_t cap, const char *in) { snprintf(out, cap, "%s", in); }
const char *json_text(const cJSON *o, const char *k) {
    const cJSON *v = cJSON_GetObjectItemCaseSensitive(o, k);
    return cJSON_IsString(v) ? v->valuestring : "";
}
int state_save_locked(void) {
    if (reject_save) return -1;
    saved = orbit.jobs[0]; writes++; return 0;
}
bool source_enabled_locked(const Release *r) { return strcmp(r->source, "disabled") != 0; }
bool remote_link_missing_locked(const Release *r) { (void)r; return false; }
const char *remote_library_filename_locked(const Release *r, bool request) {
    (void)r; metadata_requests += request; return online ? "fixture-v1.10.exfat" : "";
}
const cJSON *remote_library_pspkg_links_locked(const Release *listing, const Release *game, bool request) {
    (void)listing; (void)game; (void)request; return NULL;
}
bool remote_library_pspkg_build(const Release *listing, const cJSON *link, size_t index, Release *out) {
    (void)listing; (void)link; (void)index; (void)out; return false;
}
unsigned long remote_library_generation_locked(void) { return 0; }
const Release *remote_library_options_locked(const char *id, size_t *count) {
    (void)id; *count = 0; return NULL;
}
Release *release_find(const char *id) { (void)id; return NULL; }
bool storage_matches(const Job *j) { (void)j; return connected; }
Job *job_find(const char *id) { return !strcmp(orbit.jobs[0].id, id) ? &orbit.jobs[0] : NULL; }
bool packages_registered_source(const char *id, const char *path) {
    (void)id; return !strcmp(path, "/target/fixture");
}
cJSON *packages_for_download(const char *id) { (void)id; return cJSON_Duplicate(receipt, true); }
bool orbit_is_stopping(void) { return false; }
bool history_stopping(void) { return false; }
void storage_hold_left(int which, uint64_t left) { (void)which; (void)left; }

static Release build = {.id="new-build", .title="Fixture", .title_id="PPSA12345", .platform="ps5",
                         .format="exFAT", .remote_version="1.10", .remote_edition="Standard"};
static cJSON *inventory(const char *path, const char *version) {
    cJSON *rows = cJSON_CreateArray(), *row = cJSON_CreateObject();
    cJSON_AddItemToArray(rows, row);
    cJSON_AddStringToObject(row, "path", path); cJSON_AddStringToObject(row, "titleId", "PPSA12345");
    cJSON_AddStringToObject(row, "platform", "ps5"); cJSON_AddStringToObject(row, "title", "Fixture");
    cJSON_AddStringToObject(row, "edition", "Standard"); cJSON_AddStringToObject(row, "version", version);
    cJSON_AddStringToObject(row, "format", "exFAT"); cJSON_AddTrueToObject(row, "onDrive");
    cJSON_AddTrueToObject(row, "installed");
    return rows;
}

static void detection(void) {
    char v[32];
    cJSON *rows = inventory("selected", "1.9");
    cJSON *row = cJSON_GetArrayItem(rows, 0);
    assert(library_build_version(row, &build, v) && !strcmp(v, "1.10"));
    Release r = build;
    copy_text(r.remote_edition, sizeof r.remote_edition, "Deluxe"); assert(!library_build_version(row, &r, v));
    r = build; strcpy(r.platform, "ps4"); assert(!library_build_version(row, &r, v));
    r = build; strcpy(r.title_id, "PPSA12346"); assert(!library_build_version(row, &r, v));
    r = build; strcpy(r.filename, "PPSA12346-v1.10.exfat"); assert(!library_build_version(row, &r, v));
    r = build; strcpy(r.remote_version, "1.10 or 2"); assert(!library_build_version(row, &r, v));
    r = build; r.remote_version[0] = 0; assert(!library_build_version(row, &r, v));
    strcpy(r.filename, "fixture-v1.1-v1.2.exfat"); assert(!library_build_version(row, &r, v));
    r = build; strcpy(r.format, "PKG"); strcpy(r.remote_label, "Update v1.10"); assert(!library_build_version(row, &r, v));
    strcpy(r.remote_label, "Base v1.10"); assert(library_build_version(row, &r, v));
    r = build; strcpy(r.remote_version, "1.8"); assert(library_build_version(row, &r, v) && pspkg_compare_versions(v, "1.9") < 0);
    cJSON_Delete(rows);
    orbit.releases = &build; orbit.release_count = 1;
    for (unsigned boot = 1; boot <= 2; boot++) {
        online = boot == 1;
        rows = inventory("selected", "1.9");
        library_version_choices(rows, true);
        assert(!strcmp(json_text(cJSON_GetArrayItem(rows, 0), "availableVersion"), "1.10"));
        assert(metadata_requests == boot && !orbit.job_count && !writes);
        cJSON_Delete(rows);
        rows = inventory("selected", "01.010.00");
        library_version_choices(rows, false);
        row = cJSON_GetArrayItem(rows, 0);
        assert(!*json_text(row, "availableVersion") && cJSON_GetArraySize(cJSON_GetObjectItem(row, "versions")) == 1);
        assert(metadata_requests == boot); cJSON_Delete(rows);
    }
    rows = inventory("selected", "");
    library_version_choices(rows, true);
    assert(!cJSON_GetObjectItem(cJSON_GetArrayItem(rows, 0), "versions")); cJSON_Delete(rows);
}

static void write_file(int dir, const char *name) {
    int fd = openat(dir, name, O_CREAT | O_EXCL | O_WRONLY, 0600);
    assert(fd >= 0 && write(fd, "fixture", 7) == 7 && !close(fd));
}

static void recovery(const char *root) {
    int dir = open(root, O_RDONLY | O_DIRECTORY);
    assert(dir >= 0); write_file(dir, "selected"); write_file(dir, "other"); write_file(dir, "save");
    Job *job = &orbit.jobs[0]; orbit.job_count = 1; job->release = build;
    strcpy(job->id, "replacement"); strcpy(job->status, "paused"); job->auto_install = true;
    struct LibraryReplacement *p = &job->replacement;
    strcpy(p->phase, "removal"); snprintf(p->path, sizeof p->path, "%s/selected", root);
    strcpy(p->from, "2.0"); strcpy(p->target, "1.10"); strcpy(p->edition, "Standard");
    assert(library_pin_parent(p) && !state_save_locked());
    Job initial = saved; char error[256] = "";
    assert(library_cancel_replacement(job->id, error, sizeof error) == 202);
    assert(!strcmp(job->status, "cancelled") && !job->auto_install && !faccessat(dir, "selected", F_OK, 0));
    *job = initial; assert(!state_save_locked());
    cJSON *rows = inventory(p->path, "2.0");
    struct stat st;
    assert(!fstatat(dir, "selected", &st, AT_SYMLINK_NOFOLLOW));
    cJSON *selected = cJSON_GetArrayItem(rows, 0), *other = cJSON_Duplicate(selected, true);
    cJSON_AddItemToArray(rows, other);
    assert(library_source_shared(selected, rows, false, &st));
    char other_path[1024]; snprintf(other_path, sizeof other_path, "%s/other", root);
    cJSON_ReplaceItemInObject(other, "path", cJSON_CreateString(other_path));
    assert(!library_source_shared(selected, rows, false, &st));
    assert(library_source_shared(selected, rows, true, &st));
    assert(files_remove_game_at(dir, "other", &st, error, sizeof error));
    assert(!files_remove_game_at(dir, "selected", &st, error, sizeof error));
    *job = saved; /* a new process reloads the committed pre-removal state */
    library_reconcile_replacement(rows);
    assert(!strcmp(p->phase, "removal")); /* stale inventory */
    cJSON_Delete(rows); rows = cJSON_CreateArray();
    connected = false; library_reconcile_replacement(rows); assert(!strcmp(p->phase, "removed"));
    connected = true; reject_save = true; library_reconcile_replacement(rows); assert(!strcmp(p->phase, "removed"));
    reject_save = false; library_reconcile_replacement(rows);
    assert(!strcmp(p->phase, "transfer") && !strcmp(job->status, "queued"));
    *job = saved;
    write_file(dir, "selected"); /* even a new copy at the old path survives recovery */
    unsigned before = writes;
    library_reconcile_replacement(rows); assert(writes == before);
    strcpy(job->status, "complete"); library_reconcile_replacement(rows); assert(!strcmp(p->phase, "install"));
    cJSON_Delete(rows);
    receipt = cJSON_CreateObject(); cJSON_AddStringToObject(receipt, "shadowMount", "registered");
    cJSON_AddStringToObject(receipt, "path", "/target/fixture");
    rows = inventory("/other/fixture", "1.10"); library_reconcile_replacement(rows); assert(p->phase[0]); cJSON_Delete(rows);
    rows = inventory("/target/fixture", "1.9"); library_reconcile_replacement(rows); assert(p->phase[0]); cJSON_Delete(rows);
    rows = inventory("/target/fixture", "01.010"); library_reconcile_replacement(rows); assert(!p->phase[0]);
    cJSON_Delete(rows); cJSON_Delete(receipt);
    assert(!faccessat(dir, "selected", F_OK, 0) && !faccessat(dir, "other", F_OK, 0) && !faccessat(dir, "save", F_OK, 0));
    close(dir);
}
static void native_removal(const char *root) {
    Job *j = &orbit.jobs[0];
    memset(j, 0, sizeof *j);
    j->release = build;
    strcpy(j->release.format, "PKG"); strcpy(j->status, "paused"); strcpy(j->id, "native-job");
    struct LibraryReplacement *p = &j->replacement;
    p->native = true; strcpy(p->phase, "removal"); strcpy(p->target, "1.10"); strcpy(p->edition, "Standard");
    snprintf(p->path, sizeof p->path, "%s/PPSA12345", root);
    assert(!mkdir(p->path, 0700) && library_pin_parent(p));
    int dir = open(p->path, O_RDONLY | O_DIRECTORY);
    assert(dir >= 0); write_file(dir, "app.pkg");
    cJSON *rows = cJSON_CreateArray();
    library_reconcile_replacement(rows); assert(!strcmp(p->phase, "removal"));
    assert(!unlinkat(dir, "app.pkg", 0));
    cJSON_Delete(rows); rows = inventory(p->path, "1.9");
    cJSON *row = cJSON_GetArrayItem(rows, 0);
    cJSON_ReplaceItemInObject(row, "format", cJSON_CreateString("PKG"));
    cJSON_ReplaceItemInObject(row, "onDrive", cJSON_CreateFalse());
    library_reconcile_replacement(rows); assert(!strcmp(p->phase, "removal"));
    cJSON_Delete(rows); rows = cJSON_CreateArray();
    library_reconcile_replacement(rows); assert(!strcmp(p->phase, "transfer"));
    cJSON_Delete(rows); close(dir);
}

int main(int argc, char **argv) {
    assert(argc == 2);
    detection(); recovery(argv[1]); native_removal(argv[1]);
    puts("Library version matching, cancellation, exact-copy removal and recovery passed.");
}
