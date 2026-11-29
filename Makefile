.DEFAULT_GOAL := host
XTASK ?= cargo xtask
EMBED_INPUTS := tools/xtask/src/embed.rs tools/xtask/src/dependencies.rs tools/xtask/Cargo.toml tools/xtask/Cargo.lock
NATIVE_INPUTS := tools/xtask/src/native.rs tools/xtask/src/dependencies.rs tools/release-sources.json
SOURCES := $(wildcard backend/*.c) .deps/cjson/cJSON.c
HEADERS := $(wildcard backend/*.h)
CPPFLAGS := -D_FILE_OFFSET_BITS=64 -Ibackend -Ilauncher -I.deps/cjson -I.deps/sqlite -Ibuild/generated
CFLAGS := -std=c11 -O2 -g -Wall -Wextra -Werror -Wno-misleading-indentation
HOST_CC ?= clang-19
HOST_CXX ?= clang++-19
PS5_PAYLOAD_SDK ?= /opt/ps5-payload-sdk
PS5_CC := $(PS5_PAYLOAD_SDK)/bin/prospero-clang
PS5_LIB := $(PS5_PAYLOAD_SDK)/target/user/homebrew
PS5_STRIP := $(PS5_PAYLOAD_SDK)/bin/prospero-strip
WEB_SOURCES := $(shell find src public i18n -type f) index.html deno.json deno.lock package.json
GENERATED := build/generated/assets.h build/generated/ca.h build/generated/network.h build/generated/launcher.h build/generated/messages.h
PAYLOAD_SOURCES := $(SOURCES) launcher/install.c launcher/platform_ps5.c
PAYLOAD_CC = $(PS5_CC) $(CPPFLAGS) $(CFLAGS) -DORBIT_INSTALL_LAUNCHER -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include
# The SDK opens DT_NEEDED libraries in order. AppInst uses Ipmi internally;
# retain and load Ipmi first even though Orbit does not call its API directly.
PS5_LAUNCHER_LIBS := -Wl,--push-state,--no-as-needed -lSceIpmi -Wl,--pop-state -lSceUserService -lSceAppInstUtil
PS5_ARCHIVE_DEPS := build/sqlite-ps5.o build/sevenzip-ps5.o .deps/7zip-ps5/liborbit7zip.a build/unrar-ps5.o .deps/unrar-ps5/libunrar.a
HOST_ARCHIVE_DEPS := build/sqlite-host.o build/sevenzip-host.o .deps/7zip-host/liborbit7zip.a build/unrar-host.o .deps/unrar-host/libunrar.a
ARCHIVE_LIBS := build/sqlite-ps5.o -larchive -llzma -lbz2 -lz build/sevenzip-ps5.o -Wl,--whole-archive .deps/7zip-ps5/liborbit7zip.a -Wl,--no-whole-archive build/unrar-ps5.o .deps/unrar-ps5/libunrar.a -lc++ -lc++abi -lunwind
HOST_ARCHIVE_LIBS := build/sqlite-host.o -L/usr/local/lib -l:libarchive.a -llzma -lbz2 -lz build/sevenzip-host.o -Wl,--whole-archive .deps/7zip-host/liborbit7zip.a -Wl,--no-whole-archive build/unrar-host.o .deps/unrar-host/libunrar.a -lstdc++
HOST_CPPFLAGS := -I.deps/host/include
HOST_LDFLAGS := -L.deps/host/lib
ifeq ($(shell uname -s),Darwin)
  LLVM_PREFIX ?= $(shell brew --prefix llvm@19)
  OPENSSL_PREFIX ?= $(shell brew --prefix openssl@3)
  HOST_CC = $(LLVM_PREFIX)/bin/clang
  HOST_CXX = $(LLVM_PREFIX)/bin/clang++
  HOST_CPPFLAGS += -D_DARWIN_C_SOURCE -Dst_atim=st_atimespec -Dst_mtim=st_mtimespec -Dst_ctim=st_ctimespec -I$(OPENSSL_PREFIX)/include
  HOST_LDFLAGS += -L$(OPENSSL_PREFIX)/lib
  HOST_ARCHIVE_LIBS := build/sqlite-host.o .deps/host/lib/libarchive.a -llzma -lbz2 -lz -liconv -lxml2 build/sevenzip-host.o -Wl,-force_load,.deps/7zip-host/liborbit7zip.a build/unrar-host.o .deps/unrar-host/libunrar.a -lc++
else
  HOST_ARCHIVE_LIBS := $(subst -L/usr/local/lib -l:libarchive.a,.deps/host/lib/libarchive.a,$(HOST_ARCHIVE_LIBS))
endif
PS5_BACKEND_LIBS := -L$(PS5_LIB)/lib -lcurl -lmicrohttpd -lssl -lcrypto $(ARCHIVE_LIBS)
PAYLOAD_LIBS := $(PS5_BACKEND_LIBS) $(PS5_LAUNCHER_LIBS)
PS5_FS_WRAPS := -Wl,--wrap=openat -Wl,--wrap=mkdirat -Wl,--wrap=fstatat -Wl,--wrap=linkat -Wl,--wrap=renameat -Wl,--wrap=unlinkat -Wl,--wrap=futimens
.PHONY: host payload payload-core test-launcher
SQLITE_FLAGS := -O2 -DSQLITE_OMIT_LOAD_EXTENSION -DSQLITE_OMIT_SHARED_CACHE -DSQLITE_THREADSAFE=1 -DSQLITE_TEMP_STORE=3 -DSQLITE_DEFAULT_MEMSTATUS=0
.deps/sqlite/sqlite3.c .deps/sqlite/sqlite3.h &: tools/xtask/src/dependencies.rs
	$(XTASK) deps sqlite
build/sqlite-host.o: .deps/sqlite/sqlite3.c .deps/sqlite/sqlite3.h Makefile
	@mkdir -p build
	$(HOST_CC) $(SQLITE_FLAGS) -c $< -o $@
build/sqlite-ps5.o: .deps/sqlite/sqlite3.c .deps/sqlite/sqlite3.h Makefile
	@mkdir -p build
	$(PS5_CC) $(SQLITE_FLAGS) -c $< -o $@
.deps/7zip-host/liborbit7zip.a: tools/7zip-orbit.mak $(NATIVE_INPUTS)
	HOST_CC="$(HOST_CC)" HOST_CXX="$(HOST_CXX)" $(XTASK) deps 7zip host
.deps/7zip-ps5/liborbit7zip.a: tools/7zip-orbit.mak $(NATIVE_INPUTS)
	PS5_PAYLOAD_SDK="$(PS5_PAYLOAD_SDK)" $(XTASK) deps 7zip ps5
build/sevenzip-host.o: backend/sevenzip.cpp backend/sevenzip.h .deps/7zip-host/liborbit7zip.a
	$(HOST_CXX) -std=c++17 -O2 -Wall -Wextra -Werror -I.deps/7zip/CPP -c $< -o $@
build/sevenzip-ps5.o: backend/sevenzip.cpp backend/sevenzip.h .deps/7zip-ps5/liborbit7zip.a
	$(PS5_PAYLOAD_SDK)/bin/prospero-clang++ -std=c++17 -O2 -Wall -Wextra -Werror -I.deps/7zip/CPP -c $< -o $@
# RARLAB's UnRAR for multithreaded archive extraction.
UNRAR_FLAGS := -std=c++17 -O2 -Wall -Wextra -Werror -Wno-unused-parameter -Wno-dangling-else -Wno-logical-op-parentheses -Wno-switch -Wno-unused-function -Wno-unused-variable -Wno-unused-but-set-variable -Wno-deprecated-copy -Wno-missing-field-initializers -Wno-sign-compare -Ibackend -DRARDLL -DRAR_SMP -D_FILE_OFFSET_BITS=64 -D_LARGEFILE_SOURCE
.deps/unrar-host/libunrar.a: $(NATIVE_INPUTS)
	HOST_CXX="$(HOST_CXX)" $(XTASK) deps unrar host
.deps/unrar-ps5/libunrar.a: $(NATIVE_INPUTS)
	PS5_PAYLOAD_SDK="$(PS5_PAYLOAD_SDK)" $(XTASK) deps unrar ps5
build/unrar-host.o: backend/unrar.cpp backend/unrar.h backend/sevenzip.h .deps/unrar-host/libunrar.a
	@mkdir -p build
	$(HOST_CXX) $(UNRAR_FLAGS) -isystem .deps/unrar-host/src -DORBIT_DESKTOP -c $< -o $@
build/unrar-ps5.o: backend/unrar.cpp backend/unrar.h backend/sevenzip.h .deps/unrar-ps5/libunrar.a
	@mkdir -p build
	$(PS5_PAYLOAD_SDK)/bin/prospero-clang++ $(UNRAR_FLAGS) -isystem .deps/unrar-ps5/src -c $< -o $@
.deps/host/lib/libarchive.a .deps/host/lib/libmicrohttpd.a &:
	HOST_CC="$(HOST_CC)" $(XTASK) deps libraries host
build/orbit-host build/orbit-test: $(HOST_ARCHIVE_DEPS) .deps/host/lib/libarchive.a .deps/host/lib/libmicrohttpd.a Makefile
build/orbit_runtime.elf build/orbit_store.elf build/orbit_core.elf build/orbit_transfer_benchmark.elf: $(PS5_ARCHIVE_DEPS)
.deps/cjson/cJSON.c .deps/cjson/cJSON.h .deps/cacert.pem &:
	$(XTASK) deps bootstrap
build/generated/ca.h: .deps/cacert.pem $(EMBED_INPUTS)
	$(XTASK) embed ca
build/generated/assets.h: $(WEB_SOURCES) $(EMBED_INPUTS) tools/xtask/src/web.rs
	deno task typecheck
	$(XTASK) web build
build/generated/messages.h: $(EMBED_INPUTS) backend/notify.c $(wildcard i18n/*.json)
	$(XTASK) embed messages
build/generated/network.h build/generated/launcher.h &: $(EMBED_INPUTS) config/network.json launcher/sce_sys/param.json launcher/sce_sys/icon0.png
	$(XTASK) embed launcher
host: build/orbit-host
build/orbit-host: $(SOURCES) $(HEADERS) $(GENERATED)
	$(HOST_CC) $(HOST_CPPFLAGS) $(CPPFLAGS) $(CFLAGS) -DORBIT_DESKTOP $(SOURCES) -o $@ $(HOST_LDFLAGS) -lcurl -lmicrohttpd -lssl -lcrypto $(HOST_ARCHIVE_LIBS) -lpthread -lm
build/orbit-test: $(SOURCES) $(HEADERS) $(GENERATED)
	$(HOST_CC) $(HOST_CPPFLAGS) $(CPPFLAGS) $(CFLAGS) -DORBIT_DESKTOP -DORBIT_TEST $(SOURCES) -o $@ $(HOST_LDFLAGS) -lcurl -lmicrohttpd -lssl -lcrypto $(HOST_ARCHIVE_LIBS) -lpthread -lm
payload: build/orbit_store.elf
# The runtime is the copy saved on the console for payload managers to start.
build/orbit_runtime.elf: $(PAYLOAD_SOURCES) $(HEADERS) launcher/install.h $(GENERATED) Makefile
	$(PAYLOAD_CC) $(PAYLOAD_SOURCES) -o $@ $(PAYLOAD_LIBS) $(PS5_FS_WRAPS)
	$(PS5_STRIP) --strip-debug $@
# The public payload: the same server and icon setup, carrying the runtime it saves.
build/orbit_store.elf: $(PAYLOAD_SOURCES) $(HEADERS) launcher/install.h launcher/runtime_image.c $(GENERATED) build/orbit_runtime.elf Makefile
	$(PAYLOAD_CC) -DORBIT_EMBED_RUNTIME $(PAYLOAD_SOURCES) launcher/runtime_image.c -o $@ $(PAYLOAD_LIBS) $(PS5_FS_WRAPS)
.PHONY: trace-payload
trace-payload: $(PS5_ARCHIVE_DEPS) $(GENERATED)
	$(PS5_CC) $(CPPFLAGS) $(CFLAGS) -nostartfiles -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include $(filter-out backend/main.c backend/state.c,$(SOURCES)) $(TRACE_DIR)/orbit-main.c $(TRACE_DIR)/orbit-state.c diagnostics/fs_probe.c $(TRACE_DIR)/trace-crt1.o -o $(TRACE_ELF) $(PS5_BACKEND_LIBS) $(TRACE_LIBS) $(PS5_FS_WRAPS)
payload-core: build/orbit_core.elf
build/orbit_core.elf: $(SOURCES) $(HEADERS) $(GENERATED) Makefile
	$(PS5_CC) $(CPPFLAGS) $(CFLAGS) -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include $(SOURCES) -o $@ -L$(PS5_LIB)/lib -lcurl -lmicrohttpd -lssl -lcrypto $(ARCHIVE_LIBS) $(PS5_FS_WRAPS)

.PHONY: test-links
test-links: build/orbit-test
	$(XTASK) test links

.PHONY: test-icons
test-icons: build/orbit-test
	$(XTASK) test icons

# Explicit developer diagnostic; never a release dependency. The random secret
# header is generated locally under ignored build/generated before compilation.
BENCH_SOURCES := $(filter-out backend/main.c backend/api.c,$(SOURCES)) experiments/transfer-benchmark/main.c
.PHONY: transfer-benchmark-ps5
transfer-benchmark-ps5: build/orbit_transfer_benchmark.elf
build/orbit_transfer_benchmark.elf: $(BENCH_SOURCES) $(HEADERS) $(GENERATED) build/generated/benchmark-secret.h Makefile
	$(PS5_CC) $(CPPFLAGS) $(CFLAGS) -DORBIT_BENCHMARK -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include $(BENCH_SOURCES) -o $@ -L$(PS5_LIB)/lib -lcurl -lmicrohttpd -lssl -lcrypto $(ARCHIVE_LIBS) $(PS5_FS_WRAPS)
build/orbit-launcher-test: launcher/install.c launcher/install.h tests/launcher_driver.c build/generated/launcher.h
	$(HOST_CC) $(CPPFLAGS) $(CFLAGS) launcher/install.c tests/launcher_driver.c -o $@
build/orbit-launcher-platform-test: launcher/platform_ps5.c launcher/install.h tests/launcher_platform_driver.c tests/stubs/ps5/kernel.h
	$(HOST_CC) $(CPPFLAGS) $(CFLAGS) -D_DEFAULT_SOURCE -D_DARWIN_C_SOURCE -Itests/stubs -DORBIT_LAUNCHER_PLATFORM_TEST -Ddlsym=orbit_test_dlsym -Dlstat=orbit_test_lstat -Dnanosleep=orbit_test_nanosleep launcher/platform_ps5.c tests/launcher_platform_driver.c -o $@
test-launcher: build/orbit-launcher-test build/orbit-launcher-platform-test
	$(XTASK) test launcher

LIBRARY_TEST_SOURCES := backend/library_versions.c backend/library_replacement.c backend/remote_download.c backend/files.c .deps/cjson/cJSON.c tests/library_replacement_driver.c
ifeq ($(shell uname -s),Darwin)
  LIBRARY_TEST_LDFLAGS := -Wl,-dead_strip
else
  LIBRARY_TEST_LDFLAGS := -Wl,--gc-sections
endif
build/orbit-library-replacement-test: $(LIBRARY_TEST_SOURCES) $(HEADERS) build/pspkg-parser.o build/generated/ca.h Makefile
	@mkdir -p build
	$(HOST_CC) $(HOST_CPPFLAGS) $(CPPFLAGS) $(CFLAGS) -D_DEFAULT_SOURCE -DORBIT_DESKTOP -ffunction-sections -fdata-sections $(LIBRARY_TEST_SOURCES) build/pspkg-parser.o -o $@ $(LIBRARY_TEST_LDFLAGS) -lpthread -lm

.PHONY: test-library-replacement
test-library-replacement:
	$(XTASK) test library-replacement

REMOTE_TEST_SOURCES := backend/archive_account.c backend/catalog.c backend/catalog_archive.c backend/catalog_view.c backend/download_policy.c backend/favorites.c backend/providers.c backend/provider_network.c backend/pspkg.c backend/remote_catalog.c backend/remote_download.c backend/remote_sources.c backend/saved_filters.c backend/sources.c backend/state.c backend/state_file.c .deps/cjson/cJSON.c tests/remote_catalog_driver.c
build/pspkg-parser.o: backend/pspkg.c backend/pspkg.h
	@mkdir -p build
	$(HOST_CC) $(CPPFLAGS) $(CFLAGS) -c $< -o $@
build/pspkg-adapter.o: tests/fixtures/pspkg_adapter.c backend/pspkg.h
	@mkdir -p build
	$(HOST_CC) $(CPPFLAGS) $(CFLAGS) -c $< -o $@
build/orbit-pspkg-test: tests/pspkg.rs build/pspkg-parser.o build/pspkg-adapter.o
	rustc --edition 2024 --test $< -C link-arg=build/pspkg-parser.o -C link-arg=build/pspkg-adapter.o -o $@
.PHONY: test-pspkg
test-pspkg: build/orbit-pspkg-test
	./build/orbit-pspkg-test
REMOTE_TEST_SOURCES += backend/art.c backend/trust_store.c
build/orbit-remote-catalog-test: $(REMOTE_TEST_SOURCES) $(HEADERS) Makefile build/generated/ca.h build/generated/network.h build/generated/launcher.h
	@mkdir -p build
	$(HOST_CC) $(HOST_CPPFLAGS) $(HOST_LDFLAGS) $(CPPFLAGS) $(CFLAGS) -DORBIT_DESKTOP -DORBIT_TEST $(CATALOG_TEST_CPPFLAGS) $(CATALOG_TEST_CFLAGS) $(REMOTE_TEST_SOURCES) -o $@ $(LDFLAGS) $(CATALOG_TEST_LDFLAGS) -lcurl -lcrypto -lz -lpthread -lm

.PHONY: test-catalog
test-catalog:
	$(XTASK) test catalog

test-art: test-icons
test-library: test-library-replacement
