#include "library_replacement.h"
#include "library_versions.h"
#include "packages.h"
#include "pspkg.h"
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>

static bool contains_path(const char *parent, const char *path) {
    size_t n = strlen(parent);
    return n && !strncasecmp(parent, path, n) && (!path[n] || path[n] == '/');
}

bool library_source_shared(const cJSON *row, const cJSON *games, bool unique_title, const struct stat *selected) {
    const char *path = json_text(row, "path");
    const cJSON *g;
    cJSON_ArrayForEach(g, games) {
        if (row == g) continue;
        const char *other = json_text(g, "path");
        struct stat st;
        if (contains_path(path, other) || contains_path(other, path) ||
            (unique_title && !strcmp(json_text(row, "titleId"), json_text(g, "titleId"))) ||
            (selected && *other && !lstat(other, &st) && st.st_dev == selected->st_dev && st.st_ino == selected->st_ino))
            return true;
    }
    return false;
}

static bool parent_identity(const char *path, char out[64]) {
    struct stat st;
    if (lstat(path, &st) || !S_ISDIR(st.st_mode)) return false;
    snprintf(out, 64, "%llu:%llu", (unsigned long long)st.st_dev, (unsigned long long)st.st_ino);
    return true;
}

bool library_pin_parent(struct LibraryReplacement *p) {
    copy_text(p->parent, sizeof p->parent, p->path);
    char *leaf = strrchr(p->parent, '/');
    if (!leaf) return false;
    bool package_file = p->native && !strcmp(leaf, "/app.pkg");
    *leaf = 0;
    /* The shell also removes the title directory of a native app. Pin its app root. */
    if (package_file) {
        leaf = strrchr(p->parent, '/');
        if (!leaf) return false;
        *leaf = 0;
    }
    return parent_identity(p->parent, p->parent_identity);
}

static bool removed(const Job *j, const cJSON *games) {
    const struct LibraryReplacement *p = &j->replacement;
    char identity[64];
    struct stat st;
    if (!parent_identity(p->parent, identity) || strcmp(identity, p->parent_identity)) return false;
    char file[sizeof p->path + 10];
    const char *leaf = strrchr(p->path, '/');
    snprintf(file, sizeof file, "%s%s", p->path, p->native && leaf && strcmp(leaf, "/app.pkg") ? "/app.pkg" : "");
    if (!lstat(file, &st) || errno != ENOENT) return false;
    const cJSON *row;
    cJSON_ArrayForEach(row, games)
        if ((p->native && !strcmp(json_text(row, "titleId"), j->release.title_id) &&
             !strcmp(json_text(row, "format"), "PKG") && cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(row, "installed"))) ||
            (!strcmp(json_text(row, "path"), p->path) &&
            (cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(row, "onDrive")) ||
             cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(row, "mounted"))))) return false;
    return true;
}

static bool installed_target(const Job *j, const cJSON *games, const cJSON *receipt) {
    const cJSON *row;
    cJSON_ArrayForEach(row, games) {
        const char *path = json_text(row, "path"), *version = json_text(row, "version");
        if (!cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(row, "installed")) ||
            !cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(row, "onDrive")) ||
            strcmp(json_text(row, "titleId"), j->release.title_id) ||
            strcmp(json_text(row, "platform"), j->release.platform) ||
            strcmp(json_text(row, "edition"), j->replacement.edition) ||
            !library_numeric_version(version) || pspkg_compare_versions(version, j->replacement.target)) continue;
        bool package = !strcmp(j->release.format, "PKG") || !strcmp(j->release.format, "FPKG");
        if (package != !strcmp(json_text(row, "format"), "PKG")) continue;
        if (package) {
            const cJSON *pkg;
            cJSON_ArrayForEach(pkg, cJSON_GetObjectItemCaseSensitive(receipt, "packages")) {
                const char *cid = json_text(pkg, "contentId");
                if (!strcmp(json_text(pkg, "state"), "installed") && strlen(cid) > 16 &&
                    !strncmp(cid + 7, j->release.title_id, 9) && cid[16] == '_' &&
                    (!j->replacement.native || !strcmp(path, j->replacement.path))) return true;
            }
        } else if (!strcmp(json_text(receipt, "shadowMount"), "registered")) {
            if (packages_registered_source(j->id, path)) return true;
        }
    }
    return false;
}

void library_reconcile_replacement(const cJSON *games) {
    pthread_mutex_lock(&orbit.mutex);
    for (size_t i = 0; i < orbit.job_count && !orbit.stop && !orbit.state_failed; i++) {
        Job *j = &orbit.jobs[i];
        if (!j->replacement.phase[0]) continue;
        Job previous = *j;
        if (job_awaits_replacement(j)) {
            bool observed = !strcmp(j->replacement.phase, "removed");
            if (!observed && !removed(j, games)) continue;
            bool drive = storage_matches(j), enabled = source_enabled_locked(&j->release);
            if (!drive || !enabled) {
                if (observed) continue;
                copy_text(j->replacement.phase, sizeof j->replacement.phase, "removed");
                copy_text(j->error, sizeof j->error, drive ? "This download option is no longer available." :
                          "Reconnect the selected drive first.");
            } else {
                copy_text(j->replacement.phase, sizeof j->replacement.phase, "transfer");
                copy_text(j->status, sizeof j->status, "queued");
                j->error[0] = 0;
            }
        } else if (!strcmp(j->status, "complete")) {
            cJSON *receipt = packages_for_download(j->id);
            bool verified = installed_target(j, games, receipt);
            bool installed = !strcmp(json_text(receipt, "shadowMount"), "registered");
            const cJSON *pkg;
            cJSON_ArrayForEach(pkg, cJSON_GetObjectItemCaseSensitive(receipt, "packages"))
                if (!strcmp(json_text(pkg, "state"), "installed")) installed = true;
            cJSON_Delete(receipt);
            const char *next = verified ? "" : installed ? "verify" : "install";
            if (!strcmp(j->replacement.phase, next)) continue;
            copy_text(j->replacement.phase, sizeof j->replacement.phase, next);
        } else continue;
        if (state_save_locked()) *j = previous;
        else pthread_cond_broadcast(&orbit.changed);
    }
    pthread_mutex_unlock(&orbit.mutex);
}

cJSON *library_replacement_snapshot(void) {
    cJSON *out = NULL;
    pthread_mutex_lock(&orbit.mutex);
    for (size_t i = 0; i < orbit.job_count; i++) {
        Job *j = &orbit.jobs[i];
        if (!j->replacement.phase[0]) continue;
        out = cJSON_CreateObject();
        cJSON_AddStringToObject(out, "id", j->id);
        cJSON_AddStringToObject(out, "title", j->release.title);
        cJSON_AddStringToObject(out, "path", j->replacement.path);
        cJSON_AddStringToObject(out, "from", j->replacement.from);
        cJSON_AddStringToObject(out, "target", j->replacement.target);
        cJSON_AddStringToObject(out, "phase", j->replacement.phase);
        cJSON_AddStringToObject(out, "status", j->status);
        cJSON *receipt = !strcmp(j->status, "complete") ? packages_for_download(j->id) : NULL;
        const char *detail = j->error;
        if (receipt && !strcmp(json_text(receipt, "state"), "error")) detail = json_text(receipt, "message");
        if (receipt && (!strcmp(json_text(receipt, "shadowMount"), "unavailable") ||
                        !strcmp(json_text(receipt, "shadowMount"), "unconfirmed"))) detail = json_text(receipt, "shadowMountMessage");
        const cJSON *pkg;
        cJSON_ArrayForEach(pkg, cJSON_GetObjectItemCaseSensitive(receipt, "packages"))
            if (!strcmp(json_text(pkg, "state"), "error")) detail = json_text(pkg, "message");
        cJSON_AddStringToObject(out, "error", detail);
        cJSON_Delete(receipt);
        cJSON_AddBoolToObject(out, "native", j->replacement.native);
        break;
    }
    pthread_mutex_unlock(&orbit.mutex);
    return out;
}

int library_cancel_replacement(const char *id, char *error, size_t cap) {
    pthread_mutex_lock(&orbit.mutex);
    Job *j = job_find(id);
    int rc = 409;
    if (j && j->replacement.phase[0] && ((job_awaits_replacement(j) && !strcmp(j->status, "paused")) ||
        !strcmp(j->status, "cancelled"))) {
        Job previous = *j;
        j->replacement.phase[0] = 0; j->auto_install = false;
        copy_text(j->status, sizeof j->status, "cancelled");
        if (state_save_locked()) { *j = previous; rc = 503; }
        else rc = 202;
    }
    if (rc != 202) copy_text(error, cap, "This item changed. Check the list again.");
    pthread_mutex_unlock(&orbit.mutex);
    return rc;
}
