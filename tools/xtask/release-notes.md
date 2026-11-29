## Use or update the browser version (Media)

Download `orbit_store.elf` and its checksum, then run it through your payload manager or ELF loader. Open the Orbit shortcut in the **Media tab**, or pair a phone at `http://<ps5-ip>:34177/` on the same network.

Existing users can update the service through **App settings → Update / reinstall**, choose **Stop Orbit to restart**, then run the saved `/data/orbit-store/orbit_store.elf` or a synced manager copy. Loading a replacement while Orbit is running saves it for the next start. Pairing, source choices and the queue remain saved.

## Downloads and source

- `orbit_store.elf` and `orbit_store.elf.sha256`: download service and browser interface.
- `{{source_bundle}}`: complete application source, corresponding dependency sources, licence notices and rebuild instructions.

Run `shasum -a 256 -c <filename>.sha256` beside each binary to verify it. Source-bundle contents have their own `SOURCE-SHA256SUMS`.

Orbit Store is in **beta**. The game catalogue offers single-file FFPFSC, exFAT, FPKG and PKG options. After downloading or transferring a package to PS5, choose **Install on PS5**. For bundles, select each package explicitly; the downloaded files are retained. Keep the PS5 awake during downloads. ShadowMountPlus installs packages and registers game images and folders. See the [guides](https://github.com/saawant12/orbit-store-ps5/tree/main/guides) for setup and troubleshooting.

Orbit Store is free software under GPL-3.0-or-later. The application source is built from commit `{{commit}}`; component sources and licences are listed in `THIRD-PARTY-NOTICES.md` and `SOURCES.json`.
