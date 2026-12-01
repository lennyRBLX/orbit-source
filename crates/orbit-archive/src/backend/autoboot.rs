use std::{
    borrow::Cow,
    ffi::{CStr, CString, c_char, c_int},
    io::{self, ErrorKind, Read, Write},
    os::fd::OwnedFd,
    ptr,
};

use super::{
    extract::copy_text,
    fs,
    json::{self, Json},
    public_feed::running_version,
};

#[path = "autoboot_files.rs"]
mod files;

use files::{
    beside, concat, edit_list, ensure_copy, ensure_dir, is_dir, is_file, read_list, read_regular,
    same_content,
};

const STATE_DIR: &CStr = c"/data/orbit-store";
const SAVED: &CStr = c"/data/orbit-store/orbit_store.elf";
const VERSION: &CStr = c"/data/orbit-store/saved-version.txt";
const SETTINGS: &CStr = c"/data/orbit-store/integrations.json";
const PAYLOAD_MANAGER: &CStr = c"/data/pldmgr";
const PAYLOAD_COPY: &CStr = c"/data/pldmgr/payloads/orbit_store/orbit_store.elf";
const PAYLOAD_LIST: &CStr = c"/data/pldmgr/autoload.txt";
const HOMEBREW: &CStr = c"/data/homebrew";
const HOMEBREW_COPY: &CStr = c"/data/homebrew/OrbitStore/eboot.elf";
const MISSING_SAVED: &CStr = c"Orbit's saved copy is missing. Run orbit_store.elf again.";
const MAX_IMAGE: usize = 64 * 1024 * 1024;

#[repr(C)]
struct NativeContext {
    root: *const c_char,
    port: c_int,
    available: bool,
}

unsafe extern "C" {
    fn orbit_autoboot_context() -> NativeContext;
    fn orbit_art_fallback_icon(size: *mut usize) -> *const u8;
    fn orbit_version_compare(left: *const c_char, right: *const c_char) -> c_int;
    fn cJSON_AddObjectToObject(object: *mut Json, key: *const c_char) -> *mut Json;
    fn cJSON_HasObjectItem(object: *const Json, key: *const c_char) -> c_int;
}

struct System<'a> {
    root: &'a CStr,
    port: c_int,
    available: bool,
}

impl System<'static> {
    fn current() -> Self {
        let native = unsafe { orbit_autoboot_context() };
        // The root points to Orbit's startup-only configuration.
        Self {
            root: unsafe { CStr::from_ptr(native.root) },
            port: native.port,
            available: native.available,
        }
    }
}

impl System<'_> {
    fn path(&self, suffix: &CStr) -> CString {
        concat(self.root.to_bytes(), suffix.to_bytes())
    }

    fn display<'a>(&self, path: &'a CStr) -> &'a CStr {
        CStr::from_bytes_with_nul(&path.to_bytes_with_nul()[self.root.count_bytes()..])
            .expect("path has the system root prefix")
    }

    fn lock(&self) -> io::Result<OwnedFd> {
        ensure_dir(&self.path(STATE_DIR))?;
        files::lock(&self.path(c"/data/orbit-store/autoboot.lock"))
    }

    fn saved_version(&self) -> CString {
        let Ok(mut bytes) = read_regular(&self.path(VERSION), 63) else {
            return c"".to_owned();
        };
        if let Some(end) = bytes.iter().position(|&byte| byte == 0) {
            bytes.truncate(end);
        }
        CString::new(bytes).expect("version has no embedded NUL")
    }

    fn integrations(&self) -> io::Result<Integrations> {
        let bytes = match read_regular(&self.path(SETTINGS), 4096) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Integrations::default()),
            Err(error) => return Err(error),
        };
        Integrations::decode(bytes).ok_or_else(|| ErrorKind::InvalidData.into())
    }

    fn save_integrations(&self, settings: Integrations) -> io::Result<()> {
        ensure_copy(&self.path(SETTINGS), settings.encode().as_bytes(), 0o600)?;
        Ok(())
    }

    fn list_payload_manager(&self, image: &[u8], version: &CStr) -> io::Result<()> {
        for dir in [
            c"/data/pldmgr/payloads",
            c"/data/pldmgr/payloads/orbit_store",
        ] {
            ensure_dir(&self.path(dir))?;
        }
        ensure_copy(&self.path(PAYLOAD_COPY), image, 0o755)?;
        let path = self.path(c"/data/pldmgr/payloads/orbit_store/orbit_store.elf.json");
        // Preserve fields written by Payload Manager and update Orbit's display version.
        let metadata = match read_regular(&path, 64 * 1024) {
            Ok(bytes) => Document::parse(bytes, false).ok_or(ErrorKind::InvalidData)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Document::new(unsafe { json::cJSON_CreateObject() })
                    .ok_or(ErrorKind::OutOfMemory)?
            }
            Err(error) => return Err(error),
        };
        if unsafe { cJSON_HasObjectItem(metadata.0, c"name".as_ptr()) } == 0 {
            unsafe { json::add_text(metadata.0, c"name", c"Orbit Store") };
        }
        if unsafe { cJSON_HasObjectItem(metadata.0, c"description".as_ptr()) } == 0 {
            let description = CString::new(format!(
                "Download manager for PS5. Open the Orbit Store icon or port {}.",
                self.port
            ))
            .expect("description is ASCII");
            unsafe { json::add_text(metadata.0, c"description", &description) };
        }
        if !version.is_empty() {
            unsafe {
                json::cJSON_DeleteItemFromObjectCaseSensitive(metadata.0, c"version".as_ptr());
                json::add_text(metadata.0, c"version", version);
            }
        }
        let encoded = unsafe { json::cJSON_PrintUnformatted(metadata.0) };
        if encoded.is_null() {
            return Err(ErrorKind::OutOfMemory.into());
        }
        let data = unsafe { CStr::from_ptr(encoded) };
        let written = ensure_copy(&path, data.to_bytes(), 0o644);
        unsafe { json::cJSON_free(encoded.cast()) };
        written.map(|_| ())
    }

    fn list_homebrew(&self, image: &[u8]) -> io::Result<()> {
        for dir in [
            c"/data/homebrew/OrbitStore",
            c"/data/homebrew/OrbitStore/sce_sys",
        ] {
            ensure_dir(&self.path(dir))?;
        }
        ensure_copy(&self.path(HOMEBREW_COPY), image, 0o755)?;
        let mut length = 0;
        let icon = unsafe { orbit_art_fallback_icon(&mut length) };
        let icon = unsafe { std::slice::from_raw_parts(icon, length) };
        ensure_copy(
            &self.path(c"/data/homebrew/OrbitStore/sce_sys/icon0.png"),
            icon,
            0o644,
        )?;
        Ok(())
    }

    fn refresh(&self, image: &[u8], version: &CStr) -> io::Result<()> {
        let settings = self.integrations().inspect_err(|_| {
            log(b"Orbit: manager preferences could not be read; external copies are unchanged.\n");
        })?;
        let mut success = true;
        if settings.payload_manager
            && is_dir(&self.path(PAYLOAD_MANAGER))
            && self.list_payload_manager(image, version).is_err()
        {
            success = false;
            log(b"Orbit auto-start: could not list Orbit in Payload Manager.\n");
        }
        if settings.homebrew_launcher
            && is_dir(&self.path(HOMEBREW))
            && self.list_homebrew(image).is_err()
        {
            success = false;
            log(b"Orbit auto-start: could not list Orbit in Homebrew Launcher.\n");
        }
        for list in files::autoload_lists(self.root) {
            if !read_list(&list).is_ok_and(|list| list.enabled) {
                continue;
            }
            let output = beside(&list);
            if ensure_copy(&output, image, 0o755).is_err() {
                success = false;
                let _ = writeln!(
                    io::stdout().lock(),
                    "Orbit auto-start: could not update {}",
                    self.display(&output).to_string_lossy()
                );
            }
        }
        if success {
            Ok(())
        } else {
            Err(io::Error::other("manager copy failed"))
        }
    }

    fn saved(&self) -> io::Result<Vec<u8>> {
        let contents = read_regular(&self.path(SAVED), MAX_IMAGE)?;
        if contents.starts_with(b"\x7fELF") {
            Ok(contents)
        } else {
            Err(ErrorKind::InvalidData.into())
        }
    }

    fn install(&self, image: Option<&[u8]>, version: Option<&CStr>) -> c_int {
        if !self.available {
            return 0;
        }
        let Ok(_lock) = self.lock() else {
            log(b"Orbit auto-start: start-up settings cannot be locked.\n");
            return -1;
        };
        let mut changed = Ok(false);
        if let Some(image) = image {
            changed = ensure_copy(&self.path(SAVED), image, 0o755);
            if changed.is_err() {
                log(b"Orbit auto-start: cannot save /data/orbit-store/orbit_store.elf.\n");
            } else if let Some(version) = version {
                changed = changed.and_then(|changed| {
                    ensure_copy(&self.path(VERSION), version.to_bytes(), 0o600).map(|_| changed)
                });
            }
        }
        let external = self
            .saved()
            .and_then(|saved| self.refresh(&saved, &self.saved_version()));
        match (changed, external) {
            (Ok(changed), Ok(())) => c_int::from(changed),
            _ => -1,
        }
    }

    fn status(&self) -> *mut Json {
        let out = unsafe { json::cJSON_CreateObject() };
        add_bool(out, c"available", self.available);
        if !self.available {
            return out;
        }
        let settings =
            self.integrations().unwrap_or_else(|_| {
                unsafe {
                    json::add_text(out, c"preferencesError",
                    c"Manager preferences could not be read. Automatic copy updates are paused.");
                }
                Integrations::default()
            });
        unsafe { json::add_text(out, c"savedPath", SAVED) };
        add_bool(out, c"saved", is_file(&self.path(SAVED)));

        let manager = object(out, c"payloadManager");
        add_bool(manager, c"managed", settings.payload_manager);
        add_bool(manager, c"installed", is_dir(&self.path(PAYLOAD_MANAGER)));
        add_bool(manager, c"listed", is_file(&self.path(PAYLOAD_COPY)));
        let list = read_list(&self.path(PAYLOAD_LIST)).unwrap_or_default();
        add_bool(manager, c"enabled", list.enabled);
        add_bool(
            manager,
            c"switchOn",
            files::switch_on(&self.path(c"/data/pldmgr/pldmgr_config.txt")),
        );
        unsafe {
            json::cJSON_AddNumberToObject(manager, c"otherEntries".as_ptr(), list.other as f64)
        };

        let lists =
            unsafe { json::cJSON_AddArrayToObject(object(out, c"autoloadTxt"), c"files".as_ptr()) };
        for path in files::autoload_lists(self.root) {
            let item = unsafe { json::cJSON_CreateObject() };
            if unsafe { json::cJSON_AddItemToArray(lists, item) } == 0 {
                unsafe { json::cJSON_Delete(item) };
                break;
            }
            unsafe { json::add_text(item, c"path", self.display(&path)) };
            add_bool(
                item,
                c"enabled",
                read_list(&path).unwrap_or_default().enabled,
            );
        }

        let homebrew = object(out, c"homebrewLauncher");
        add_bool(homebrew, c"managed", settings.homebrew_launcher);
        add_bool(homebrew, c"installed", is_dir(&self.path(HOMEBREW)));
        add_bool(homebrew, c"listed", is_file(&self.path(HOMEBREW_COPY)));
        add_bool(
            object(out, c"etaHEN"),
            c"installed",
            is_dir(&self.path(c"/data/etaHEN")),
        );
        out
    }

    fn set_integration(&self, manager: &CStr, enable: bool) -> Action {
        if !self.available {
            return Err(error(
                409,
                c"Manager integration is set up from Orbit on your PS5.",
            ));
        }
        let directory = match manager.to_bytes() {
            b"payload-manager" => PAYLOAD_MANAGER,
            b"homebrew-launcher" => HOMEBREW,
            _ => return Err(error(404, c"Unknown payload manager.")),
        };
        let _lock = self
            .lock()
            .map_err(|_| error(503, c"Orbit's manager settings are busy. Try again."))?;
        let mut settings = self.integrations().map_err(|_| {
            error(
                503,
                c"Manager preferences could not be read. No manager files were changed.",
            )
        })?;
        let image = if enable {
            if !is_dir(&self.path(directory)) {
                return Err(error(409, c"This payload manager is not installed."));
            }
            Some(self.saved().map_err(|_| error(409, MISSING_SAVED))?)
        } else {
            None
        };
        let payload_manager = directory == PAYLOAD_MANAGER;
        if payload_manager {
            settings.payload_manager = enable;
        } else {
            settings.homebrew_launcher = enable;
        }
        self.save_integrations(settings).map_err(|_| {
            error(
                503,
                c"Could not save your choice. No manager files were changed.",
            )
        })?;
        if let Some(image) = image {
            let listed = if payload_manager {
                self.list_payload_manager(&image, &self.saved_version())
            } else {
                self.list_homebrew(&image)
            };
            listed.map_err(|_| error(
                503, c"Your choice was saved, but Orbit could not finish adding its copy. Retry setup."
            ))?;
        }
        Ok(())
    }

    fn set_startup(&self, manager: &CStr, enable: bool) -> Action {
        if !self.available {
            return Err(error(409, c"Auto-start is set up from Orbit on your PS5."));
        }
        let payload_manager = match manager.to_bytes() {
            b"payload-manager" => true,
            b"autoload-txt" => false,
            _ => return Err(error(404, c"Unknown payload manager.")),
        };
        let _lock = self
            .lock()
            .map_err(|_| error(503, c"Orbit's start-up settings are busy. Try again."))?;
        let image = self.saved().ok();
        if enable && image.is_none() {
            return Err(error(409, MISSING_SAVED));
        }
        if payload_manager {
            return self.set_payload_startup(enable, image.as_deref());
        }
        self.set_autoload_startup(enable, image.as_deref())
    }

    fn set_payload_startup(&self, enable: bool, image: Option<&[u8]>) -> Action {
        if !is_dir(&self.path(PAYLOAD_MANAGER)) {
            return Err(error(
                409,
                c"Payload Manager isn't installed on this console.",
            ));
        }
        if enable
            && !self
                .integrations()
                .is_ok_and(|settings| settings.payload_manager)
        {
            return Err(error(
                409,
                c"Choose Add Orbit under Payload managers before enabling auto-start.",
            ));
        }
        let write = (|| {
            if enable {
                self.list_payload_manager(image.expect("saved image checked"), c"")?;
            }
            edit_list(&self.path(PAYLOAD_LIST), enable, true)
        })();
        write.map_err(|_| error(503, c"Could not update Payload Manager's autoload list."))
    }

    fn set_autoload_startup(&self, enable: bool, image: Option<&[u8]>) -> Action {
        let lists = files::autoload_lists(self.root);
        if lists.is_empty() {
            return Err(error(409, c"No autoload.txt was found. Orbit won't create one, because a new autoload.txt stops your autoloader from opening Payload Manager."));
        }
        for list in lists {
            let copy = beside(&list);
            let write = (|| {
                if enable {
                    ensure_copy(&copy, image.expect("saved image checked"), 0o755)?;
                }
                edit_list(&list, enable, false)
            })();
            if write.is_err() {
                let mut detail = b"Could not update ".to_vec();
                detail.extend_from_slice(self.display(&list).to_bytes());
                detail.push(b'.');
                return Err((503, Cow::Owned(detail)));
            }
            if !enable && image.is_some_and(|image| same_content(&copy, image).unwrap_or(false)) {
                let _ = fs::unlink(libc::AT_FDCWD, &copy, false);
            }
        }
        Ok(())
    }
}

struct Document(*mut Json);

impl Document {
    fn new(object: *mut Json) -> Option<Self> {
        let result = Self(object);
        (unsafe { json::cJSON_IsObject(object) } != 0).then_some(result)
    }

    fn parse(mut bytes: Vec<u8>, strict: bool) -> Option<Self> {
        bytes.push(0);
        let value = unsafe {
            json::cJSON_ParseWithLengthOpts(
                bytes.as_ptr().cast(),
                bytes.len(),
                ptr::null_mut(),
                strict.into(),
            )
        };
        Self::new(value)
    }

    fn field(&self, name: &CStr) -> *const Json {
        unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, name.as_ptr()) }
    }

    fn boolean(&self, name: &CStr) -> Option<bool> {
        let field = self.field(name);
        unsafe {
            if json::cJSON_IsTrue(field) != 0 {
                Some(true)
            } else if json::cJSON_IsFalse(field) != 0 {
                Some(false)
            } else {
                None
            }
        }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

#[derive(Clone, Copy, Default)]
struct Integrations {
    payload_manager: bool,
    homebrew_launcher: bool,
}

impl Integrations {
    fn decode(bytes: Vec<u8>) -> Option<Self> {
        let document = Document::parse(bytes, true)?;
        let schema = document.field(c"schemaVersion");
        if unsafe { json::cJSON_IsNumber(schema) == 0 || (*schema).number != 1.0 } {
            return None;
        }
        Some(Self {
            payload_manager: document.boolean(c"payloadManager")?,
            homebrew_launcher: document.boolean(c"homebrewLauncher")?,
        })
    }

    fn encode(self) -> String {
        format!(
            "{{\"schemaVersion\":1,\"payloadManager\":{},\"homebrewLauncher\":{}}}\n",
            self.payload_manager, self.homebrew_launcher
        )
    }
}

fn add_bool(object: *mut Json, key: &CStr, value: bool) {
    unsafe { json::cJSON_AddBoolToObject(object, key.as_ptr(), value.into()) };
}

fn object(parent: *mut Json, key: &CStr) -> *mut Json {
    unsafe { cJSON_AddObjectToObject(parent, key.as_ptr()) }
}

fn log(bytes: &[u8]) {
    let _ = io::stdout().lock().write_all(bytes);
}

type Action = Result<(), (c_int, Cow<'static, [u8]>)>;

fn error(code: c_int, text: &'static CStr) -> (c_int, Cow<'static, [u8]>) {
    (code, Cow::Borrowed(text.to_bytes()))
}

unsafe fn c_text<'a>(input: *const c_char) -> Option<&'a CStr> {
    (!input.is_null()).then(|| unsafe { CStr::from_ptr(input) })
}

unsafe fn image_bytes<'a>(image: *const u8, size: usize) -> Option<&'a [u8]> {
    // The Rust and native callers keep the image allocation alive through the call.
    (!image.is_null()).then(|| unsafe { std::slice::from_raw_parts(image, size) })
}

unsafe fn export_file(
    path: &CStr,
    limit: usize,
    elf_only: bool,
    data: *mut *mut u8,
    length: *mut usize,
) -> c_int {
    unsafe {
        data.write(ptr::null_mut());
        length.write(0);
    }
    let (mut file, size) = match files::open_regular(path, limit) {
        Ok(value) => value,
        Err(error) => return fs::status_code(Err(error)),
    };
    let Some(capacity) = size.checked_add(1) else {
        return fs::status_code(Err(io::Error::from_raw_os_error(libc::EIO)));
    };
    // Existing C callers use free(). Read into the final allocation even for large images.
    let copied = unsafe { libc::calloc(capacity, 1).cast::<u8>() };
    if copied.is_null() {
        return fs::status_code(Err(io::Error::from_raw_os_error(libc::EIO)));
    }
    let bytes = unsafe { std::slice::from_raw_parts_mut(copied, size) };
    if file.read_exact(bytes).is_err() {
        unsafe { libc::free(copied.cast()) };
        return fs::status_code(Err(io::Error::from_raw_os_error(libc::EIO)));
    }
    unsafe { length.write(size) };
    if elf_only && !bytes.starts_with(b"\x7fELF") {
        unsafe { libc::free(copied.cast()) };
        return -1;
    }
    unsafe { data.write(copied) };
    0
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn read_regular_file(
    path: *const c_char,
    limit: usize,
    data: *mut *mut u8,
    length: *mut usize,
) -> c_int {
    let path = unsafe { CStr::from_ptr(path) };
    unsafe { export_file(path, limit, false, data, length) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn autoboot_saved_image(data: *mut *mut u8, length: *mut usize) -> c_int {
    unsafe {
        export_file(
            &System::current().path(SAVED),
            MAX_IMAGE,
            true,
            data,
            length,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn autoboot_saved_version(output: *mut c_char, cap: usize) {
    unsafe { copy_text(output, cap, System::current().saved_version().to_bytes()) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn autoboot_install(
    image: *const u8,
    length: usize,
    version: *const c_char,
) -> c_int {
    System::current().install(unsafe { image_bytes(image, length) }, unsafe {
        c_text(version)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn autoboot_sync(image: *const u8, length: usize) -> c_int {
    let system = System::current();
    let mut image = unsafe { image_bytes(image, length) };
    let saved = system.saved_version();
    let version = running_version();
    if image.is_some()
        && !saved.is_empty()
        && unsafe { orbit_version_compare(saved.as_ptr(), version.as_ptr()) } > 0
    {
        let _ = writeln!(
            io::stdout().lock(),
            "Orbit: keeping the newer saved copy ({}); this session runs {}.",
            saved.to_string_lossy(),
            version.to_string_lossy()
        );
        image = None;
    }
    system.install(image, image.map(|_| version))
}

#[unsafe(no_mangle)]
extern "C" fn autoboot_status() -> *mut Json {
    System::current().status()
}

fn respond(result: Action, output: *mut c_char, cap: usize) -> c_int {
    match result {
        Ok(()) => 200,
        Err((status, message)) => {
            unsafe { copy_text(output, cap, &message) };
            status
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn integration_set(
    manager: *const c_char,
    enable: bool,
    output: *mut c_char,
    cap: usize,
) -> c_int {
    let manager = unsafe { c_text(manager) }.unwrap_or(c"");
    respond(
        System::current().set_integration(manager, enable),
        output,
        cap,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn autoboot_set(
    manager: *const c_char,
    enable: bool,
    output: *mut c_char,
    cap: usize,
) -> c_int {
    let manager = unsafe { c_text(manager) }.unwrap_or(c"");
    respond(System::current().set_startup(manager, enable), output, cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_no_manager_consent_by_default_and_preserves_the_settings_schema() {
        assert_eq!(
            Integrations::default().encode(),
            "{\"schemaVersion\":1,\"payloadManager\":false,\"homebrewLauncher\":false}\n"
        );
        assert_eq!(
            Integrations {
                payload_manager: true,
                homebrew_launcher: false
            }
            .encode(),
            "{\"schemaVersion\":1,\"payloadManager\":true,\"homebrewLauncher\":false}\n"
        );
    }
}
