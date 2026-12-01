/* Shared native Release field list. Keep these in ABI order. */
RELEASE_TEXT(id, 24)
RELEASE_TEXT(title, 128)
RELEASE_TEXT(title_id, 16)
RELEASE_TEXT(format, 12)
RELEASE_TEXT(filename, 160)
RELEASE_TEXT(url, 2048)
RELEASE_TEXT(sha256, 65)
RELEASE_TEXT(source, 16)
RELEASE_TEXT(game_id, ORBIT_GAME_ID_CAP)
RELEASE_TEXT(platform, 8)
RELEASE_TEXT(addon_id, ORBIT_GAME_ID_CAP)
RELEASE_TEXT(base_game_id, ORBIT_GAME_ID_CAP)
RELEASE_TEXT(base_title, 128)
RELEASE_TEXT(addon_type, 24)
RELEASE_TEXT(content_id, 64)
RELEASE_TEXT(requirements, 2048) /* Selected DLC edition's requirements JSON. */
RELEASE_TEXT(browser_url, 256)
RELEASE_TEXT(remote_catalog_id, 25)
RELEASE_TEXT(remote_label, 128)
RELEASE_TEXT(remote_version, 32)
RELEASE_TEXT(remote_region, 32)
RELEASE_TEXT(remote_edition, 128)
RELEASE_TEXT(remote_filename, 160)
RELEASE_TEXT(remote_source_page, 256)
RELEASE_SCALAR(bool, remote_filename_synthetic)
RELEASE_SCALAR(bool, remote_image_suffix_added)
RELEASE_TEXT(remote_format_hint, 12)
RELEASE_TEXT(remote_compression_hint, 8)
RELEASE_TEXT(remote_choice, 65) /* Fingerprint of the selected PSPKG choice. */
RELEASE_TEXT(remote_provider_page, 256)
RELEASE_TEXT(pspkg_mirrors, 2048) /* Ordered fallback routes for a verified PSPKG file. */
RELEASE_TEXT(mirror_key, 65)
RELEASE_TEXT(remote_group, 24)
RELEASE_TEXT(remote_alias, 24)
RELEASE_SCALAR(bool, remote_page) /* The provider page defines the stable identity. */
RELEASE_TEXT(compression, 8) /* zip, 7z, rar, or empty for a plain file. */
RELEASE_TEXT(archive_password, 129)
RELEASE_SCALAR(int64_t, size)
RELEASE_SCALAR(int64_t, extracted_size)
RELEASE_SCALAR(int64_t, display_size) /* Estimate. Never used to verify a transfer. */
RELEASE_TEXT(content_format, 8) /* Legacy v8 display subtype. */
RELEASE_TEXT(asset_compression, 8) /* Game assets, independent of the outer archive. */
RELEASE_SCALAR(bool, archive_unverified)
RELEASE_SCALAR(unsigned, viking_context) /* 1 system browser, 2 native dialog, 3 remote pass. */
RELEASE_SCALAR(int, viking_user) /* Only this user's login can authorize the job. */
RELEASE_SCALAR(bool, viking_authenticated)
