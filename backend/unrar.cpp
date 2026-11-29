// RAR archives through RARLAB's UnRAR (see unrar.h). UnRAR runs in test mode:
// it unpacks into its own memory and hands every block to Orbit's callbacks,
// which check names, write, flush and publish everything themselves. It reads
// only the descriptor Orbit opened, never a path, and never opens volumes.
#include "unrar.h"
#include "rar.hpp"
#include <algorithm>
#include <cstdio>
#include <cstring>
#include <memory>
#include <new>
#include <string>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>
#include <utility>

namespace {
const char *const kMemory = "Not enough memory to extract this archive on the PS5. Use Orbit Zero to extract it on a computer.";
const char *const kUnreadable = "Could not read the archive from the drive. Check the drive, then retry.";

struct Entry {
    std::string path;
    int64_t size;
    bool directory, included;
};
struct Context {
    const SevenCallbacks *cb;
    void *user;
    std::wstring password;
    bool passwordAsked = false;
    bool writing = false; // Data belongs to an entry Orbit is extracting.
    int result = 0;
};

int CALLBACK callback(UINT msg, LPARAM user, LPARAM p1, LPARAM p2) {
    Context *c = reinterpret_cast<Context *>(user);
    switch (msg) {
    case UCM_PROCESSDATA:
        if (c->cb->stopped(c->user)) { c->result = 1; return -1; }
        if (c->writing && (c->result = c->cb->write(c->user, reinterpret_cast<const void *>(p1), (size_t)p2)))
            return -1;
        return 1;
    case UCM_NEEDPASSWORDW: {
        c->passwordAsked = true;
        wchar_t *out = reinterpret_cast<wchar_t *>(p1);
        if (c->password.empty() || c->password.size() >= (size_t)p2) return -1;
        wmemcpy(out, c->password.c_str(), c->password.size() + 1);
        return 1;
    }
    case UCM_NEEDPASSWORD:
        c->passwordAsked = true;
        return -1; // Orbit's password is given in the wide form above.
    case UCM_CHANGEVOLUME:
    case UCM_CHANGEVOLUMEW:
        return -1; // Multi-part archives aren't supported.
    case UCM_LARGEDICT:
        return -1; // Larger than UnRAR's 4 GB default: refused.
    }
    return 0;
}

// RARLAB's C++ Archive accepts a native descriptor. Its destructor owns the
// duplicate, so reopening for the second pass never resolves a filesystem path.
struct Reader {
    CommandData cmd;
    Archive arc{&cmd};
};

// Why UnRAR stopped on an entry, as Orbit says it.
int failure(int code, bool encrypted, const Context &ctx, char *error, size_t cap) {
    switch (code) {
    case ERAR_MISSING_PASSWORD:
    case ERAR_BAD_PASSWORD: return -2;
    case ERAR_BAD_DATA:
        // RAR4 can't tell a wrong password from damaged data.
        if (encrypted && ctx.passwordAsked) return -2;
        snprintf(error, cap, "The archive is damaged: an extracted file failed its checksum.");
        return -1;
    case ERAR_UNKNOWN_FORMAT: snprintf(error, cap, "The archive uses a compression method Orbit can't extract."); return -1;
    case ERAR_NO_MEMORY:
    case ERAR_LARGE_DICT: snprintf(error, cap, "%s", kMemory); return -1;
    case ERAR_EREAD: snprintf(error, cap, "%s", kUnreadable); return -1;
    case ERAR_EOPEN:
    case ERAR_BAD_ARCHIVE: snprintf(error, cap, "The archive is incomplete: it ends before all of its files."); return -1;
    }
    return -1;
}

int reader_error(const Reader &r, RAR_EXIT status, const Context &ctx, char *error, size_t cap) {
    if (ctx.result) return ctx.result;
    if (r.cmd.DllError) return failure(r.cmd.DllError, r.arc.FileHead.Encrypted || r.arc.Encrypted, ctx, error, cap);
    switch (status) {
    case RARX_SUCCESS: return 0;
    case RARX_BADPWD: return -2;
    case RARX_MEMORY: return failure(ERAR_NO_MEMORY, false, ctx, error, cap);
    case RARX_CRC: return failure(ERAR_BAD_DATA, r.arc.FileHead.Encrypted || r.arc.Encrypted, ctx, error, cap);
    case RARX_READ: return failure(ERAR_EREAD, false, ctx, error, cap);
    default: return -1;
    }
}

int read_pass(int fd, Context &ctx, std::vector<Entry> *entries, bool extracting, char *error, size_t cap) {
    ErrHandler.Clean();
    // Keep the decoder's working structures off the payload worker's stack.
    auto reader = std::make_unique<Reader>();
    CommandData &cmd = reader->cmd;
    Archive &arc = reader->arc;
    cmd.Command = L"T";
    cmd.Test = true;
    cmd.VersionControl = 1;
    cmd.FileArgs.AddString(L"*");
    arc.FileName = L"archive.rar";
    cmd.AddArcName(arc.FileName);
    cmd.Callback = callback;
    cmd.UserData = reinterpret_cast<LPARAM>(&ctx);
    int input = dup(fd);
    if (input < 0) { snprintf(error, cap, "%s", kUnreadable); return -1; }
    arc.SetHandle(input);
    if (lseek(input, 0, SEEK_SET) < 0) { snprintf(error, cap, "%s", kUnreadable); return -1; }

    try {
        if (!arc.IsArchive(true)) {
            int rc = reader_error(*reader, ErrHandler.GetErrorCode(), ctx, error, cap);
            if (rc) return rc;
            return ctx.passwordAsked ? -2 : -1;
        }
        if (arc.Volume) {
            snprintf(error, cap, "Multi-part archives aren't supported.");
            return -1;
        }
        std::unique_ptr<CmdExtract> unpack;
        if (extracting) {
            unpack = std::make_unique<CmdExtract>(&cmd);
            unpack->ExtractArchiveInit(arc);
        }
        size_t index = 0;
        for (;;) {
            if (ctx.cb->stopped(ctx.user)) return 1;
            size_t header_size = arc.SearchBlock(HEAD_FILE);
            int rc = reader_error(*reader, ErrHandler.GetErrorCode(), ctx, error, cap);
            if (rc) return rc;
            if (arc.FailedHeaderDecryption) return -2;
            if (arc.BrokenHeader) return failure(ERAR_BAD_DATA, arc.Encrypted, ctx, error, cap);
            if (!header_size) break;
            if (index >= ORBIT_ARCHIVE_MAX_ENTRIES) {
                snprintf(error, cap, "The archive has too many entries.");
                return -1;
            }
            const FileHeader &h = arc.FileHead;
            if (h.SplitBefore || h.SplitAfter) {
                snprintf(error, cap, "Multi-part archives aren't supported.");
                return -1;
            }
            std::string path;
            WideToUtf(h.FileName, path);
            const int64_t size = h.Dir ? 0 : h.UnpSize;
            if (size < 0) return -1;
            unsigned type = h.HSType == HSYS_WINDOWS ? 0 : (h.FileAttr & S_IFMT);
            bool unsafe = h.RedirType != FSREDIR_NONE || (type && type != S_IFREG && type != S_IFDIR);
            if (!extracting) {
                int check = ctx.cb->check(ctx.user, path.c_str(), size, h.Dir, unsafe);
                if (check && check != 2) return check;
                if (entries) entries->push_back({std::move(path), size, h.Dir, !check});
                arc.SeekToNext();
            } else {
                if (index >= entries->size()) return -1;
                const Entry &entry = (*entries)[index];
                if (entry.path != path || entry.size != size || entry.directory != h.Dir ||
                    (entry.included && unsafe)) return -1;
                if (entry.included && (rc = ctx.cb->begin(ctx.user, path.c_str(), size, h.Dir))) return rc;
                ctx.writing = entry.included && !h.Dir;
                if (ctx.writing || arc.Solid) {
                    // A skipped member of a solid archive still feeds the dictionary.
                    cmd.DllOpMode = ctx.writing ? RAR_TEST : RAR_SKIP;
                    bool repeat = false;
                    unpack->ExtractCurrentFile(arc, header_size, repeat);
                    ctx.writing = false;
                    rc = reader_error(*reader, ErrHandler.GetErrorCode(), ctx, error, cap);
                    if (rc) return rc;
                    if (repeat) return -1;
                }
                arc.SeekToNext();
                if (entry.included && (rc = ctx.cb->end(ctx.user))) return rc;
            }
            ++index;
        }
        if (extracting && index != entries->size()) return -1;
        return 0;
    } catch (RAR_EXIT status) {
        return reader_error(*reader, status, ctx, error, cap);
    }
}

int decode(int fd, const char *password, const SevenCallbacks *cb, void *user,
           char *error, size_t cap, bool inspect) {
    unsigned char signature[7] = {};
    if (pread(fd, signature, sizeof signature, 0) != (ssize_t)sizeof signature ||
        memcmp(signature, "Rar!\x1a\x07", 6) || (signature[6] != 0 && signature[6] != 1)) {
        snprintf(error, cap, "This download is not a rar archive.");
        return -1;
    }
    Context ctx{cb, user};
    if (password && *password && !UtfToWide(password, ctx.password)) return -1;
    std::vector<Entry> entries;
    int rc = read_pass(fd, ctx, inspect ? nullptr : &entries, false, error, cap);
    if (rc || inspect) return rc;
    if (std::none_of(entries.begin(), entries.end(), [](const Entry &e) { return e.included; })) return 0;
    return read_pass(fd, ctx, &entries, true, error, cap);
}

int invoke(int fd, const char *password, const SevenCallbacks *cb, void *user,
           char *error, size_t cap, bool inspect) {
    int result;
    error[0] = 0;
    try { result = decode(fd, password, cb, user, error, cap, inspect); }
    catch (const std::bad_alloc &) { snprintf(error, cap, "%s", kMemory); return -1; }
    catch (...) { result = -1; }
    if (result == -2) snprintf(error, cap, "The archive password is missing or incorrect. The downloaded archive was kept.");
    else if (result == -1 && !*error) snprintf(error, cap, "The archive is damaged or uses an unsupported compression method.");
    return result;
}
} // namespace

extern "C" int unrar_inspect(int fd, const char *password, const SevenCallbacks *cb, void *user,
                             char *error, size_t cap) {
    return invoke(fd, password, cb, user, error, cap, true);
}
extern "C" int unrar_extract(int fd, const char *password, const SevenCallbacks *cb,
                             void *user, char *error, size_t cap) {
    return invoke(fd, password, cb, user, error, cap, false);
}
