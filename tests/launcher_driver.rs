use std::ffi::CString;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use orbit_archive::launcher::{Error, Registration, ensure_at};

struct Fixture {
    record: PathBuf,
    prepare_error: i32,
    register_error: i32,
    prepared: u32,
    registered: u32,
}

impl Registration for Fixture {
    fn missing(&self) -> bool {
        !self.record.exists()
    }

    fn prepare(&mut self) -> Result<(), Error> {
        self.prepared += 1;
        if self.prepare_error == 0 {
            Ok(())
        } else {
            Err(Error::system(
                "title-registration-unavailable",
                libc::ENOSYS,
            ))
        }
    }

    fn register(&mut self) -> Result<(), Error> {
        self.registered += 1;
        if self.register_error != 0 {
            return Err(Error {
                step: "register-title",
                system: 0,
                platform: self.register_error,
            });
        }
        File::create(&self.record).unwrap();
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [state, parent, prepare_error, register_error] = args.as_slice() else {
        return Err("expected state, app directory and two error codes".into());
    };
    let state = Path::new(state);
    let dir = File::open(state)?;
    let parent = CString::new(parent.as_bytes())?;
    let mut fixture = Fixture {
        record: state.join("fixture-registration"),
        prepare_error: prepare_error.to_string_lossy().parse()?,
        register_error: register_error.to_string_lossy().parse()?,
        prepared: 0,
        registered: 0,
    };
    let result = ensure_at(dir.as_fd(), &parent, &mut fixture);
    let (status, error) = match result {
        Ok(registered) => (i32::from(registered), String::new()),
        Err(error) => (-1, error.to_string()),
    };
    println!(
        "result {status} {} {}\n{error}",
        fixture.prepared, fixture.registered
    );
    Ok(())
}
