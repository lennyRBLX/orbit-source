"""Exercise Library replacement with a temporary drive and the host C compiler."""
import os
import platform
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
with tempfile.TemporaryDirectory() as temp:
    binary = Path(temp) / "library-replacement-test"
    flags = ["-std=c11", "-D_DEFAULT_SOURCE", "-DORBIT_DESKTOP", "-ffunction-sections", "-fdata-sections",
             "-Ibackend", "-Ilauncher", "-I.deps/cjson", "-Ibuild/generated"]
    if platform.system() == "Darwin":
        flags += ["-D_DARWIN_C_SOURCE", "-Dst_atim=st_atimespec", "-Dst_mtim=st_mtimespec", "-Dst_ctim=st_ctimespec", "-Wl,-dead_strip"]
        for include in ("/opt/homebrew/opt/openssl/include", "/usr/local/opt/openssl/include"):
            if Path(include).is_dir():
                flags += ["-I" + include]
                break
    else:
        flags += ["-Wl,--gc-sections"]
    sources = ["tests/library_replacement_driver.c", "backend/library_versions.c", "backend/library_replacement.c",
               "backend/pspkg.c", "backend/remote_download.c", "backend/files.c", ".deps/cjson/cJSON.c"]
    subprocess.run([os.environ.get("CC", "cc"), *flags, *sources, "-o", str(binary), "-lpthread", "-lm"], cwd=ROOT, check=True)
    subprocess.run([str(binary), temp], check=True)
