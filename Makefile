.DEFAULT_GOAL := host
XTASK ?= cargo xtask
CARGO ?= cargo
ARCHIVE_MANIFEST := crates/orbit-archive/Cargo.toml
NATIVE_TEST_MANIFEST := tools/native-tests/Cargo.toml
NATIVE_TEST_INPUTS := $(NATIVE_TEST_MANIFEST) tools/native-tests/Cargo.lock tools/native-tests/build.rs tools/native-tests/src/lib.rs
ARCHIVE_INPUTS := $(ARCHIVE_MANIFEST) crates/orbit-archive/build.rs backend/release_fields.h backend/orbit.h backend/remote_metadata_fields.h backend/remote_sources.h crates/orbit-archive/Cargo.lock config/notification-messages.json tools/notification_messages.rs $(wildcard i18n/*.json crates/orbit-archive/src/*.rs crates/orbit-archive/src/pspkg/*.rs crates/orbit-archive/src/backend/*.rs crates/orbit-archive/src/backend/launcher/*.rs)
HOST_RUST_ARCHIVE := build/rust-archive-host/release/liborbit_archive.a
PS5_RUSTC ?= rustc
PS5_RUST_TARGET := build/orbit-ps5.json
PS5_RUST_ARCHIVE := build/rust-archive-ps5/orbit-ps5/release/liborbit_archive.a
EMBED_INPUTS := tools/xtask/src/embed.rs tools/xtask/src/dependencies.rs tools/xtask/Cargo.toml tools/xtask/Cargo.lock
SOURCES := $(wildcard backend/*.c) .deps/cjson/cJSON.c
HEADERS := $(wildcard backend/*.h)
CPPFLAGS := -D_FILE_OFFSET_BITS=64 -Ibackend -Ilauncher -I.deps/cjson -I.deps/sqlite -Ibuild/generated
CFLAGS := -std=c11 -O2 -g -Wall -Wextra -Werror -Wno-misleading-indentation
HOST_CC ?= clang-19
PS5_PAYLOAD_SDK ?= /opt/ps5-payload-sdk
PS5_CC := $(PS5_PAYLOAD_SDK)/bin/prospero-clang
PS5_LIB := $(PS5_PAYLOAD_SDK)/target/user/homebrew
PS5_STRIP := $(PS5_PAYLOAD_SDK)/bin/prospero-strip
WEB_SOURCES := $(shell find src public i18n -type f) index.html deno.json deno.lock package.json
GENERATED := build/generated/assets.h build/generated/ca.h build/generated/network.h build/generated/launcher.h
PAYLOAD_SOURCES := $(SOURCES)
PAYLOAD_CC = $(PS5_CC) $(CPPFLAGS) $(CFLAGS) -DORBIT_INSTALL_LAUNCHER -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include
# The SDK opens DT_NEEDED libraries in order. AppInst uses Ipmi internally;
# retain and load Ipmi first even though Orbit does not call its API directly.
PS5_LAUNCHER_LIBS := -Wl,--push-state,--no-as-needed -lSceIpmi -Wl,--pop-state -lSceUserService -lSceAppInstUtil
PS5_ARCHIVE_DEPS := build/sqlite-ps5.o $(PS5_RUST_ARCHIVE) $(PS5_LIB)/lib/libarchive.a $(PS5_LIB)/lib/orbit-libarchive-openssl
HOST_ARCHIVE_DEPS := build/sqlite-host.o $(HOST_RUST_ARCHIVE)
HOST_ARCHIVE_CRYPTO_STAMP := .deps/host/lib/orbit-libarchive-openssl
ARCHIVE_LIBS := build/sqlite-ps5.o $(PS5_RUST_ARCHIVE) -larchive -llzma -lbz2 -lz -lc++ -lc++abi -lunwind -Wl,--gc-sections
HOST_ARCHIVE_LIBS := build/sqlite-host.o $(HOST_RUST_ARCHIVE) .deps/host/lib/libarchive.a -llzma -lbz2 -lz -lstdc++ -ldl -lrt -lutil
HOST_CPPFLAGS := -I.deps/host/include
HOST_LDFLAGS := -L.deps/host/lib
ifeq ($(shell uname -s),Darwin)
  HOST_ARCHIVE_CRYPTO_STAMP :=
  LLVM_PREFIX ?= $(shell brew --prefix llvm@19)
  LIBCLANG_PATH ?= $(LLVM_PREFIX)/lib
  NATIVE_TEST_ENV := LIBCLANG_PATH="$(LIBCLANG_PATH)"
  OPENSSL_PREFIX ?= $(shell brew --prefix openssl@3)
  HOST_CC = $(LLVM_PREFIX)/bin/clang
  MACOSX_DEPLOYMENT_TARGET ?= 14.0
  HOST_RUST_ENV := MACOSX_DEPLOYMENT_TARGET="$(MACOSX_DEPLOYMENT_TARGET)"
  HOST_CPPFLAGS += -D_DARWIN_C_SOURCE -Dst_atim=st_atimespec -Dst_mtim=st_mtimespec -Dst_ctim=st_ctimespec -I$(OPENSSL_PREFIX)/include
  HOST_LDFLAGS += -L$(OPENSSL_PREFIX)/lib
  HOST_ARCHIVE_LIBS := build/sqlite-host.o $(HOST_RUST_ARCHIVE) .deps/host/lib/libarchive.a -llzma -lbz2 -lz -liconv -lxml2 -lc++
endif
PS5_BACKEND_LIBS := -L$(PS5_LIB)/lib -lcurl -lmicrohttpd $(ARCHIVE_LIBS) -lssl -lcrypto
PAYLOAD_LIBS := $(PS5_BACKEND_LIBS) $(PS5_LAUNCHER_LIBS)
PS5_WRAPS := -Wl,--wrap=openat -Wl,--wrap=mkdirat -Wl,--wrap=fstatat -Wl,--wrap=linkat -Wl,--wrap=renameat -Wl,--wrap=unlinkat -Wl,--wrap=futimens -Wl,--wrap=clock_nanosleep
.PHONY: host safari payload payload-core
SQLITE_FLAGS := -O2 -DSQLITE_OMIT_LOAD_EXTENSION -DSQLITE_OMIT_SHARED_CACHE -DSQLITE_THREADSAFE=1 -DSQLITE_TEMP_STORE=3 -DSQLITE_DEFAULT_MEMSTATUS=0
.deps/sqlite/sqlite3.c .deps/sqlite/sqlite3.h &: tools/xtask/src/dependencies.rs
	$(XTASK) deps sqlite
build/sqlite-host.o: .deps/sqlite/sqlite3.c .deps/sqlite/sqlite3.h Makefile
	@mkdir -p build
	$(HOST_CC) $(SQLITE_FLAGS) -c $< -o $@
build/sqlite-ps5.o: .deps/sqlite/sqlite3.c .deps/sqlite/sqlite3.h Makefile
	@mkdir -p build
	$(PS5_CC) $(SQLITE_FLAGS) -c $< -o $@
$(HOST_RUST_ARCHIVE): $(ARCHIVE_INPUTS)
	$(HOST_RUST_ENV) $(CARGO) build --locked --manifest-path $(ARCHIVE_MANIFEST) --features backend --release --target-dir build/rust-archive-host
# The PS5 loader has no native ELF TLS. Rebuild std for the FreeBSD ABI
# with pthread-backed thread locals. Rust 1.100+ and its rust-src are required.
$(PS5_RUST_TARGET): Makefile
	@mkdir -p build
	RUSTC_BOOTSTRAP=1 $(PS5_RUSTC) -Z unstable-options --print target-spec-json --target x86_64-unknown-freebsd > $@.tmp
	sed 's/"has-thread-local": true/"has-thread-local": false/' $@.tmp > $@
	@rm -f $@.tmp
$(PS5_RUST_ARCHIVE): $(ARCHIVE_INPUTS) $(PS5_RUST_TARGET) tools/ps5-rustc build/generated/launcher-manifest.json launcher/sce_sys/icon0.png Makefile
	PS5_PAYLOAD_SDK="$(PS5_PAYLOAD_SDK)" RUSTC_BOOTSTRAP=1 RUSTC="$(PS5_RUSTC)" RUSTC_WRAPPER="$(CURDIR)/tools/ps5-rustc" \
	  CC_orbit_ps5="$(PS5_CC)" CXX_orbit_ps5="$(PS5_PAYLOAD_SDK)/bin/prospero-clang++" AR_orbit_ps5="$(PS5_PAYLOAD_SDK)/bin/prospero-ar" \
	  CRATE_CC_NO_DEFAULTS=1 CXXFLAGS_orbit_ps5="-Dopen=orbit_unrar_open" \
	  $(CARGO) -Zjson-target-spec -Zbuild-std=std,panic_unwind build --locked --lib --manifest-path $(ARCHIVE_MANIFEST) --features ps5,launcher --release --target $(PS5_RUST_TARGET) --target-dir build/rust-archive-ps5
$(PS5_LIB)/lib/libarchive.a $(PS5_LIB)/lib/orbit-libarchive-openssl &:
	PS5_PAYLOAD_SDK="$(PS5_PAYLOAD_SDK)" $(XTASK) deps libraries ps5
.deps/host/lib/libarchive.a .deps/host/lib/libmicrohttpd.a $(HOST_ARCHIVE_CRYPTO_STAMP) &:
	HOST_CC="$(HOST_CC)" $(XTASK) deps libraries host
build/orbit-host build/orbit-test: $(HOST_ARCHIVE_DEPS) .deps/host/lib/libarchive.a .deps/host/lib/libmicrohttpd.a $(HOST_ARCHIVE_CRYPTO_STAMP) Makefile
build/orbit_runtime.elf build/orbit_store.elf build/orbit_core.elf build/orbit_transfer_benchmark.elf: $(PS5_ARCHIVE_DEPS)
.deps/cjson/cJSON.c .deps/cjson/cJSON.h .deps/cacert.pem &:
	$(XTASK) deps bootstrap
build/generated/ca.h: .deps/cacert.pem $(EMBED_INPUTS)
	$(XTASK) embed ca
build/generated/assets.h: $(WEB_SOURCES) $(EMBED_INPUTS) tools/xtask/src/web.rs tools/xtask/src/web_bundle.rs
	deno task typecheck
	$(XTASK) web build
build/generated/network.h build/generated/launcher.h build/generated/launcher-manifest.json &: $(EMBED_INPUTS) config/network.json launcher/sce_sys/param.json launcher/sce_sys/icon0.png
	$(XTASK) embed launcher
host: build/orbit-host
safari: host
	$(XTASK) web safari
HOST_COMPILE = $(HOST_CC) $(HOST_CPPFLAGS) $(CPPFLAGS) $(CFLAGS) -DORBIT_DESKTOP
TEST_COMPILE = $(HOST_COMPILE) -DORBIT_TEST
RUNTIME_COMPILE = $(PAYLOAD_CC)
EMBED_COMPILE = $(PAYLOAD_CC) -DORBIT_EMBED_RUNTIME
CORE_COMPILE = $(PS5_CC) $(CPPFLAGS) $(CFLAGS) -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include
HOST_NATIVE_DEPS := .deps/host/lib/libarchive.a .deps/host/lib/libmicrohttpd.a $(HOST_ARCHIVE_CRYPTO_STAMP)
PS5_NATIVE_DEPS := $(PS5_LIB)/lib/libarchive.a $(PS5_LIB)/lib/orbit-libarchive-openssl
NATIVE_INPUTS := $(GENERATED) .deps/sqlite/sqlite3.h .deps/cjson/cJSON.h

# Refresh the variant stamp only when its effective command or toolchain
# changes. Keeping one stamp per variant also handles switching flags back.
.PHONY: force-native-flags
build/obj/%/flags: force-native-flags
	@mkdir -p $(@D)
	@set -e; { printf '%s\n' '$($*_COMPILE)'; command -v $(firstword $($*_COMPILE)); $(firstword $($*_COMPILE)) --version; } > $@.tmp; \
	  if cmp -s $@.tmp $@; then rm -f $@.tmp; else mv $@.tmp $@; fi

# Include the guard throughout the actual dependency closure of every
# shared unit. A future macro-dependent unit must get a distinct object.
build/obj/runtime-guard.h: Makefile
	@mkdir -p $(@D)
	@echo '#pragma GCC poison ORBIT_EMBED_RUNTIME' > $@

define native_objects
$(1)_OBJECTS := $(patsubst %.c,build/obj/$(1)/%.o,$(2))
$$($(1)_OBJECTS): build/obj/$(1)/%.o: %.c build/obj/$(1)/flags Makefile | $$(NATIVE_INPUTS) $(3)
	@mkdir -p $$(@D)
	$$($(1)_COMPILE) $$(NATIVE_GUARD) -MMD -MP -MF $$@.d -MT $$@ -c $$< -o $$@
-include $$($(1)_OBJECTS:%=%.d)
endef

$(eval $(call native_objects,HOST,$(SOURCES),$(HOST_NATIVE_DEPS)))
$(eval $(call native_objects,TEST,$(SOURCES),$(HOST_NATIVE_DEPS)))
$(eval $(call native_objects,CORE,$(SOURCES),$(PS5_NATIVE_DEPS)))
$(eval $(call native_objects,RUNTIME,$(PAYLOAD_SOURCES),$(PS5_NATIVE_DEPS)))
$(eval $(call native_objects,EMBED,backend/main.c,$(PS5_NATIVE_DEPS)))
SHARED_OBJECTS := $(filter-out build/obj/RUNTIME/backend/main.o,$(RUNTIME_OBJECTS))
$(SHARED_OBJECTS): NATIVE_GUARD := -include build/obj/runtime-guard.h
$(SHARED_OBJECTS): build/obj/runtime-guard.h
STORE_OBJECTS := $(subst build/obj/RUNTIME/backend/main.o,$(EMBED_OBJECTS),$(RUNTIME_OBJECTS))

build/orbit-host: $(HOST_OBJECTS)
	$(HOST_COMPILE) $(HOST_OBJECTS) -o $@ $(HOST_LDFLAGS) -lcurl -lmicrohttpd $(HOST_ARCHIVE_LIBS) -lssl -lcrypto -lpthread -lm
build/orbit-test: $(TEST_OBJECTS)
	$(TEST_COMPILE) $(TEST_OBJECTS) -o $@ $(HOST_LDFLAGS) -lcurl -lmicrohttpd $(HOST_ARCHIVE_LIBS) -lssl -lcrypto -lpthread -lm
payload: build/orbit_store.elf
# The runtime is the copy saved on the console for payload managers to start.
build/orbit_runtime.elf: $(RUNTIME_OBJECTS) Makefile
	$(PAYLOAD_CC) $(RUNTIME_OBJECTS) -o $@ $(PAYLOAD_LIBS) $(PS5_WRAPS)
	$(PS5_STRIP) --strip-debug $@
# The public payload: the same server and icon setup, carrying the runtime it saves.
build/orbit-runtime-image.o: build/orbit_runtime.elf
	$(PS5_PAYLOAD_SDK)/bin/prospero-objcopy -I binary -O elf64-x86-64 -B i386:x86-64 \
	  --rename-section .data=.rodata,alloc,load,readonly,data,contents \
	  --redefine-sym _binary_build_orbit_runtime_elf_start=orbit_runtime_image \
	  --redefine-sym _binary_build_orbit_runtime_elf_end=orbit_runtime_image_end $< $@
build/orbit_store.elf: $(STORE_OBJECTS) build/orbit-runtime-image.o Makefile
	$(EMBED_COMPILE) $(STORE_OBJECTS) build/orbit-runtime-image.o -o $@ $(PAYLOAD_LIBS) $(PS5_WRAPS)
.PHONY: trace-payload
trace-payload: $(PS5_ARCHIVE_DEPS) $(GENERATED)
	$(PS5_CC) $(CPPFLAGS) $(CFLAGS) -nostartfiles -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include $(filter-out backend/main.c,$(SOURCES)) $(TRACE_DIR)/orbit-main.c diagnostics/fs_probe.c $(TRACE_DIR)/trace-crt1.o -o $(TRACE_ELF) $(PS5_BACKEND_LIBS) $(TRACE_LIBS) $(PS5_WRAPS)
payload-core: build/orbit_core.elf
build/orbit_core.elf: $(CORE_OBJECTS) Makefile
	$(CORE_COMPILE) $(CORE_OBJECTS) -o $@ -L$(PS5_LIB)/lib -lcurl -lmicrohttpd $(ARCHIVE_LIBS) -lssl -lcrypto $(PS5_WRAPS)

.PHONY: test-archives
test-archives:
	$(HOST_RUST_ENV) $(CARGO) test --locked --manifest-path $(ARCHIVE_MANIFEST) --features backend --target-dir build/rust-archive-host
	$(CARGO) test --locked --manifest-path tools/xtask/Cargo.toml --bin orbit-xtask archive::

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
	$(PS5_CC) $(CPPFLAGS) $(CFLAGS) -DORBIT_BENCHMARK -Wno-unreachable-code-generic-assoc -I$(PS5_LIB)/include $(BENCH_SOURCES) -o $@ -L$(PS5_LIB)/lib -lcurl -lmicrohttpd $(ARCHIVE_LIBS) -lssl -lcrypto $(PS5_WRAPS)

# Rust fixture drivers build the retained native modules and derive their
# foreign types from the same headers that those modules compile against.
build/orbit-library-replacement-test: tests/library_replacement_driver.rs $(NATIVE_TEST_INPUTS) $(ARCHIVE_INPUTS) $(SOURCES) $(HEADERS) build/generated/ca.h Makefile
	$(HOST_RUST_ENV) $(NATIVE_TEST_ENV) CC="$(HOST_CC)" $(CARGO) build --locked --manifest-path $(NATIVE_TEST_MANIFEST) --features library --bin orbit-library-replacement-test --target-dir build/native-tests
	cp build/native-tests/debug/orbit-library-replacement-test $@
build/orbit-remote-catalog-test: tests/remote_catalog_driver.rs $(NATIVE_TEST_INPUTS) $(ARCHIVE_INPUTS) $(SOURCES) $(HEADERS) build/generated/ca.h build/generated/network.h build/generated/launcher.h Makefile
	$(HOST_RUST_ENV) $(NATIVE_TEST_ENV) CC="$(HOST_CC)" $(CARGO) build --locked --manifest-path $(NATIVE_TEST_MANIFEST) --features catalog --bin orbit-remote-catalog-test --target-dir build/native-tests
	cp build/native-tests/debug/orbit-remote-catalog-test $@

.PHONY: test-library-replacement
test-library-replacement:
	$(XTASK) test library-replacement

.PHONY: test-pspkg
test-pspkg:
	$(CARGO) test --locked --manifest-path $(ARCHIVE_MANIFEST) --test pspkg --target-dir build/rust-archive-host

.PHONY: test-catalog
test-catalog:
	$(XTASK) test catalog

test-art: test-icons
test-library: test-library-replacement
