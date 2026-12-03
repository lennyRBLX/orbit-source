# Tests

Test index. Run and write rules: [AGENTS.md](AGENTS.md#tests).

## Conventions

`backend/` · `crates/orbit-archive/src/backend/`. `xtask/` · `tools/xtask/`. `catalog/` · `tools/xtask/src/catalog_tests/`. FF · needs Firefox. N · builds a native driver.

## Downloading

`backend/`, `tests/pspkg.rs`, `xtask/src/integration.rs`, `catalog/` · Fetch, resume and hand off downloads.

| File | Test | When | Checks |
|---|---|---|---|
| `backend/browser_agent.rs` | `download_php_is_on_pspkg_origin` | PSPKG origin | Only https pspkg.com counts; look-alikes fail. |
| `backend/browser_capture.rs` | `captures_only_provider_download_links_and_masks_identifiers` | Browser capture | Keeps provider links only, keeps wide labels, masks IDs. |
| `backend/browser_handoff.rs` | `browser_mirror_keeps_the_selected_listing_and_provider_page` | Browser handoff | Chosen mirror keeps listing and provider page. |
| `backend/browser_match.rs` | `matches_complete_routes_and_rejects_expired_or_escaped_ones` | Route matching | Whole routes in ASCII and UTF-16; expired or double-escaped fail. |
| `backend/browser_scan.rs` | `scans_chunks_for_routes_within_budget_and_cancellation` | Memory scan | Matches across chunks, recovers after bad chunks, stops on budget or cancel. |
| `backend/browser_worker.rs` | `browser_selection_rejects_changed_provider_path_or_file_identity` | Browser selection | Changed provider, path or file fails. |
| `backend/bundle.rs` | `bundle_failure_stops_ordered_downloads_and_continues_unordered_ones` | Bundle order | Failure stops ordered bundles, not unordered. |
| `backend/content_range.rs` | `content_range_reads_bounded_headers_and_exact_initial_samples` | Content-Range | Bounded parse; first sample starts at 0 with exact total. |
| `backend/debrid_account.rs` | `debrid_covers_specific_hosts_until_the_daily_limit` | TorBox hosts, limits | Most specific host on a label edge; stops at daily cap. |
| `backend/debrid_resolve.rs` | `auto_delivery_uses_the_torbox_cache_or_downloads_directly` | Auto delivery | TorBox cache, then hosts, then direct; no key skips TorBox. |
| `backend/link_worker.rs` | `tracks_one_request_and_cancels_the_active_worker_when_stopping` | Link workers | One request; stop cancels the active worker. |
| `backend/links.rs` | `links_keep_their_identity_and_clean_exfat_names` | Saved links, names | Keeps IDs, parts, images; trims exFAT names on UTF-8 edges. |
| `backend/provider_network.rs` | `blocks_non_public_networks_and_transition_addresses` | Provider addresses | Private, loopback and transition addresses fail. |
| `backend/providers.rs` | `akirabox_accepts_its_mirrors_signed_routes_and_file_hosts` | AkiraBox | Mirrors, signed routes and file hosts map to one file. |
| `backend/providers.rs` | `provider_routes_stay_on_their_provider_and_never_the_page` | Route capture | Pasted, captured, hosted routes stay on their provider, never the page. |
| `backend/providers.rs` | `providers_choose_browser_handoff_and_connection_counts` | New provider | Right handoff and connection count per provider. |
| `backend/queue.rs` | `dry_run_preserves_an_empty_partial_and_creation_claims_it` | Queue admission | Dry run keeps an empty partial; create claims it. |
| `backend/queue.rs` | `reserves_only_remaining_bytes_and_partial_names` | Space reserve | Reserves remaining bytes; matches whole path parts. |
| `backend/remote_capture.rs` | `capture_limits_pages_keeps_signatures_and_rejects_wrong_types` | Response capture | Exact page cap, short signatures kept, wrong types fail. |
| `backend/remote_fetch.rs` | `provider_protocols_allow_http_only_for_an_http_direct_request_or_fixture` | Protocols | HTTP only for HTTP direct links or fixtures. |
| `backend/remote_handoff.rs` | `assignments_keep_quotes_and_the_exact_value_boundary` | Handoff tokens | Exact quoted values; header injection fails. |
| `backend/remote_probe.rs` | `archive_selects_the_explicit_supported_file_or_reports_ambiguity` | Archive pages | Picks the one supported file, else access or ambiguity. |
| `backend/remote_probe.rs` | `probe_classifies_bans_redirects_challenges_and_logins` | Failure detection | IP ban, redirect, challenge, login, in precedence order. |
| `backend/remote_saved.rs` | `matches_the_same_file_across_providers` | Mirror fallback | Renamed copies match; other versions or formats don't. |
| `backend/remote_url.rs` | `provider_urls_stay_bound_to_their_page_rules` | Provider URL rules | Routes, landings, redirectors keep their page rules. |
| `backend/state_restore.rs` | `split_recovery_requires_compatible_schema_and_strong_etag` | Split resume | Needs compatible schema and strong ETag. |
| `backend/transfer_curl.rs` | `separate_handles_reuse_one_connection_through_the_shared_pool` | Curl pool | Separate handles share one connection. |
| `backend/transfer_disk.rs` | `sparse_resume_cursors_measure_progress_and_minimum_file_length_separately` | Resume cursors | Progress and minimum length tracked apart. |
| `backend/transfer_finish.rs` | `retry_requires_identity_and_rejects_a_stalled_disk_failure` | Retry | Same file only; no retry after a stalled disk. |
| `backend/transfer_http.rs` | `named_disposition_requires_a_single_matching_extended_filename` | Content-Disposition | Name from one matching extended filename. |
| `backend/transfer_http.rs` | `responses_accept_only_matching_ranges_and_bounded_bodies` | Range replies | Matching ranges and validators; overruns fail. |
| `backend/transfer_probe.rs` | `link_size_uses_the_full_file_for_partial_probe_responses` | Size probe | Full file size from a partial reply. |
| `backend/transfer_ranges.rs` | `only_retries_short_validated_ranges_with_a_saved_validator` | Range retry | Short range retried only with a saved validator. |
| `backend/transfer_validation.rs` | `checks_only_the_bytes_available_for_signatures` | Type sniff | RAR5 and UFS only once enough bytes arrive. |
| `backend/transfer_worker.rs` | `provider_connections_follow_free_slots_and_backoff` | Parallel connections | Capped by free slots; long backoff goes to the queue. |
| `backend/transfer_writer.rs` | `checkpoints_only_data_that_reached_the_disk` | Checkpoints | Saved after flush; never after a failed write. |
| `tests/pspkg.rs` | `forms_match_the_live_page_and_wait_limits` | PSPKG forms | Rebuilds download.php form; honours waits. |
| `tests/pspkg.rs` | `listing_capture_scopes_and_deduplicates_ascii_and_utf16_links` | PSPKG listing | Scoped, deduped ASCII and UTF-16 links. |
| `tests/pspkg.rs` | `pages_and_verified_routes_keep_their_listing_identity` | PSPKG routes | Listing identity holds in any query order. |
| `xtask/src/integration.rs` | `links` | Link to install, end to end (N) | Queue, ranges, capture, history, install, cleanup, restart. |
| `catalog/pspkg.rs` | `pspkg_handoff_accepts_provider_pages_or_verifiable_file_candidates` | PSPKG handoff (N) | Provider pages or verifiable files pass. |
| `catalog/pspkg.rs` | `pspkg_verified_session_keeps_cookies_and_post_on_one_endpoint` | PSPKG session (N) | Cookies and POST stay on one endpoint. |
| `catalog/pspkg.rs` | `pspkg_verified_download_routes_stay_bound_to_the_selected_listing` | Verified routes (N) | Bound to the chosen listing. |
| `catalog/pspkg.rs` | `pspkg_public_routes_report_challenge_missing_and_unsafe_redirects` | Public routes (N) | Reports challenge, missing, unsafe redirect. |
| `catalog/pspkg.rs` | `pspkg_job_persists_stable_page_and_separate_provider` | Saved PSPKG jobs (N) | Stable page, separate provider. |
| `catalog/pspkg.rs` | `provider_forms_and_consistent_cyberpunk_mapping` | Provider forms (N) | Parses forms; maps a known title the same way. |
| `catalog/runtime.rs` | `saved_queue_restores_durable_ranges_and_backs_up_legacy_state` | Queue restore (N) | Restores ranges; backs up old state. |

## Metadata

`backend/`, `tests/pspkg.rs`, `xtask/tests/`, `catalog/` · Catalogue, sources and options.

| File | Test | When | Checks |
|---|---|---|---|
| `backend/artwork_catalog.rs` | `artwork_routes_validate_identifiers_and_cap_playstation_width` | Artwork routes | Valid IDs and indices; caps PlayStation width only. |
| `backend/artwork_transport.rs` | `validates_browser_only_formats_by_signature` | Image types | Signature sniff; SVG and browser-only formats fail where barred. |
| `backend/browser_pspkg.rs` | `enriching_an_addon_keeps_the_classification_and_reuses_choice_identity` | Add-on details | Keeps class and choice identity. |
| `backend/browser_session.rs` | `pspkg_choices_sort_descending_and_match_their_original_slots` | Choice order | Descending; maps back to original slots. |
| `backend/catalog_index.rs` | `index_keeps_persisted_anchor_ids_and_the_first_repeated_link` | Catalogue index | Saved anchor IDs; first record wins. |
| `backend/catalog_projection.rs` | `facets_merge_matching_downloads_and_artwork_ignores_query_strings` | Browse facets | Merges matches at smallest size; artwork ignores queries. |
| `backend/catalog_view.rs` | `snapshot_decodes_gzip_and_outlives_its_cache_entry` | Catalogue delivery | Gzip decodes; reply outlives cache entry. |
| `backend/library_installed.rs` | `installed_titles_read_bounded_sfo_strings_and_clean_on_utf8_boundaries` | Installed titles | Bounded param.sfo; UTF-8-safe titles. |
| `backend/pspkg_sources.rs` | `pspkg_routes_become_one_source_per_file_with_fallbacks` | Source build | One source per file, ordered fallbacks, same from saved links. |
| `backend/pspkg_sources.rs` | `source_keywords_name_version_edition_and_firmware` | Source keywords | Version, edition, DLC, backport, firmware; file name first. |
| `backend/pspkg_sources.rs` | `sources_merge_only_matching_files` | Source merge | Merges only on matching name and size. |
| `backend/remote_capture.rs` | `metadata_origins_keep_authorities_and_ports_scoped` | Origin scope | Scoped to host and port. |
| `backend/remote_catalog.rs` | `variants_reserve_one_mirror_per_group_and_drop_only_the_failed_provider` | Variant mirrors | One alternate per group; drops only the failed provider. |
| `backend/remote_file.rs` | `direct_files_get_utf8_titles_image_suffixes_and_provider_labels` | Direct files | UTF-8 titles, image suffixes, provider labels. |
| `backend/remote_html.rs` | `named_datavaults_and_sharer_pages_give_their_file_name` | Name scrape | DataVaults and Sharer names. |
| `backend/remote_html.rs` | `page_sizes_rank_exact_evidence_above_estimates` | Size scrape | Exact beats estimate; ties are ambiguous. |
| `backend/remote_metadata.rs` | `expired_or_missing_metadata_is_invalidated_and_probed_again` | Expiry | Expired or missing is reprobed. |
| `backend/remote_metadata.rs` | `provider_probes_precede_torbox_work_and_backoff_has_a_wake_deadline` | Scheduling | Probes before TorBox; backoff has a wake time. |
| `backend/remote_mirrors.rs` | `equal_urls_choose_the_best_alias_and_incompatible_files_stay_separate` | Mirror grouping | Best alias; incompatible files apart. |
| `backend/remote_mirrors.rs` | `mirror_sizes_round_and_disagree_at_the_right_boundaries` | Mirror sizes | Rounding and disagreement edges. |
| `backend/remote_release.rs` | `stable_ids_match_saved_queue_format` | Release IDs | Match saved queues. |
| `crates/orbit-archive/src/catalog_wire.rs` | `wire_rejects_bad_gzip_members_and_unbounded_fields` | Wire decode | Bad CRC, trailing data, unbounded fields fail. |
| `crates/orbit-archive/src/title_id.rs` | `rejects_other_titles_and_extended_digits_in_filenames` | Title IDs | Exact ID from names; extra digits fail. |
| `tests/pspkg.rs` | `classifies_versions_patches_bundles_and_addons` | PSPKG classes | Version, patch, bundle, add-on; file label wins. |
| `xtask/tests/browse.rs` | `browse_filters_count_regions_and_franchises_from_catalogue_metadata` | Browse filters | Counts, regions, franchises match the cards. |
| `xtask/tests/browse_browser.rs` | `browse_and_details_request_only_visible_data` | UI fetches (FF) | Requests visible data only. |
| `xtask/tests/browse_browser.rs` | `details_keep_open_choices_and_artwork_through_service_and_catalogue_refreshes` | Details refresh (FF) | Choices and art survive refreshes. |
| `xtask/tests/browse_browser.rs` | `download_sources_follow_platform_and_pspkg_edition` | Detail sources (FF) | Follow platform and PSPKG edition. |
| `xtask/tests/browse_browser.rs` | `metadata_failures_keep_the_page_and_retry` | Metadata errors (FF) | Page stays; retries. |
| `xtask/tests/browse_pagination.rs` | `download_metadata_stays_per_source` | Source facets | Facts stay per source. |
| `xtask/tests/browse_pagination.rs` | `metadata_batches_cover_only_visible_titles_once` | Batching | Visible titles once, in scope. |
| `xtask/tests/download_choices.rs` | `delivery_mirror_and_queue_identity_follow_the_chosen_option` | Options | Mirror, size, queue identity follow the choice. |
| `xtask/tests/download_choices.rs` | `options_order_and_label_by_title_version_delivery_and_format` | Option order | By title ID, version, delivery, format. |
| `xtask/tests/download_choices.rs` | `release_dates_and_regions_filter_per_platform` | Dates, regions | Grouped per platform. |
| `catalog/catalogue.rs` | `pegasus_entry_mapping_and_format_filter` | Pegasus import (N) | Maps entries; filters formats. |
| `catalog/live.rs` | `live_pspkg_uses_only_the_selected_games_index` | Live PSPKG (N) | Selected game's index only. |
| `catalog/live.rs` | `live_game_versions_use_the_selected_games_platform` | Versions (N) | Selected game's platform. |
| `catalog/metadata.rs` | `options_filter_individually_and_resolve_selected_opaque_links` | Option resolve (N) | Filters singly; resolves chosen link. |
| `catalog/metadata.rs` | `shadowmount_images_are_verified_before_resolving_provider_links` | Image verify (N) | Verify before resolve. |
| `catalog/metadata.rs` | `provider_sizes_are_available_without_changing_transfer_length` | Provider sizes (N) | Shown; transfer length unchanged. |
| `catalog/metadata.rs` | `provider_layouts_and_confirmed_deletions` | Page layouts (N) | Reads layouts; confirms deletions. |
| `catalog/metadata.rs` | `rootz_metadata_from_nextjs_page_and_wrapped_api_response` | Rootz (N) | Page and API. |
| `catalog/metadata.rs` | `direct_metadata_range_preserves_exact_length` | Direct probe (N) | Exact length. |
| `catalog/metadata.rs` | `html_size_fixtures_cover_provider_markup_units_and_failures` | HTML sizes (N) | Markup, units, failures. |
| `catalog/metadata.rs` | `buzzheavier_metadata_and_recovery_notice` | BuzzHeavier (N) | Metadata and recovery notice. |
| `catalog/metadata.rs` | `metadata_batches_cover_all_releases_on_selected_title` | Batches (N) | Every release of the title. |
| `catalog/pspkg.rs` | `pspkg_general_sources_exclude_arabic_and_keep_platforms_separate` | PSPKG sources (N) | No Arabic-only; platforms apart. |
| `catalog/pspkg.rs` | `pspkg_links_keep_prefilter_edition_and_part_diagnostics` | Link details (N) | Edition and part kept. |
| `catalog/pspkg.rs` | `pspkg_classifies_scoped_groups_bundles_and_unlabelled_mirrors` | Grouping (N) | Groups, bundles, unlabelled mirrors. |
| `catalog/pspkg.rs` | `pspkg_filters_ads_in_public_and_verified_html` | Ads (N) | Removed from public and verified pages. |
| `catalog/runtime.rs` | `protobuf_startup_page_metadata_and_selected_downloads` | Startup (N) | Page metadata and chosen downloads. |
| `catalog/runtime.rs` | `protobuf_refresh_honors_retry_after` | Refresh timing (N) | Honours Retry-After. |

## Caching

`backend/`, `xtask/`, `catalog/` · Artwork, catalogue and choice caches.

| File | Test | When | Checks |
|---|---|---|---|
| `backend/artwork.rs` | `artwork_bodies_hand_off_once_expire_and_count_toward_the_budget` | Artwork cache | One handoff; expiry; in-flight counts to budget. |
| `backend/browser_pspkg.rs` | `cache_distinguishes_usable_waiting_and_rejected_choices` | Choice cache | Usable, waiting, rejected apart. |
| `backend/catalog_refresh.rs` | `cache_round_trip_rejects_truncation_and_trailing_data` | Disk cache | Round trips; truncated or padded fails. |
| `backend/debrid_web.rs` | `cached_file_must_match_the_selected_name_size_and_format` | TorBox cache | Name, size, format must match. |
| `xtask/src/archive/tests.rs` | `seven_zip_header_budget_blocks_fetches_but_allows_cached_reads` | Read budget | Blocks fetches; cached reads pass. |
| `xtask/tests/browse_browser.rs` | `covers_stay_cached_nearby_and_release_when_distant` | Cover loading (FF) | Near stays; far releases. |
| `xtask/tests/browse_browser.rs` | `key_art_tries_every_route_then_falls_back` | Key art (FF) | Bundled, both routes, then background. |
| `xtask/tests/browse_pagination.rs` | `artwork_cache_shares_work_and_keeps_route_variants` | Shared art cache | Shares work; keeps variants and logo policy. |
| `xtask/tests/browse_pagination.rs` | `visible_artwork_is_fetched_first_and_collected_promptly` | Art priority | Visible first; prompt collection. |
| `xtask/src/integration.rs` | `icons` | Artwork end to end (N) | Working, missing, broken covers. |
| `catalog/live.rs` | `live_artwork_handoffs_refetch_and_release_abandoned_requests` | Live handoffs (N) | Refetch; release abandoned. |
| `catalog/runtime.rs` | `protobuf_refresh_is_atomic_and_keeps_saved_jobs` | Cache swap (N) | Atomic; saved jobs kept. |

## Installing

`backend/`, `crates/orbit-archive/src/`, `xtask/` · Unpack, verify and install packages.

| File | Test | When | Checks |
|---|---|---|---|
| `backend/extract.rs` | `extraction_publishes_only_the_game_root_and_discards_failed_staging` | Extraction | Game root only; no overwrite; failed staging dropped; no symlink follow. |
| `backend/game_verify.rs` | `verify_and_repair_resolve_case_and_refuse_unsafe_sources` | Verify, repair | Fixes case with backup; unsafe sources fail. |
| `backend/package_files.rs` | `package_header_accepts_known_formats_and_checks_content_and_length` | Package headers | Known formats; content and length. |
| `backend/package_receipts.rs` | `receipts_classify_interruptions_and_refuse_unsafe_staging` | Receipts | Safe interrupt class; shared or symlinked staging fails. |
| `backend/package_reclaim.rs` | `installs_a_package_larger_than_the_free_space` | Space freeing | Frees read bytes so a too-big package fits. |
| `backend/package_reclaim.rs` | `keeps_the_package_whenever_freeing_is_unsafe` | Freeing guards | Keeps package on foreign writes, refused rename, skips, bad ranges. |
| `backend/package_reclaim.rs` | `leaves_the_package_untouched_while_space_suffices` | Freeing start | Nothing freed while space suffices. |
| `backend/package_reclaim.rs` | `reports_a_range_it_already_freed` | Freed ranges | Reports a freed range. |
| `backend/package_stream.rs` | `connections_adapt_to_speed_and_refusals` | Stream connections | Reconnects slow; lowers on refusal; climbs back. |
| `backend/package_stream.rs` | `pool_installs_from_local_providers_with_few_requests` | Stream pool | Local providers, few requests. |
| `backend/package_stream.rs` | `reads_ahead_on_the_block_grid_without_repeats` | Read-ahead | Block grid, no repeats, oldest evicted. |
| `backend/package_stream.rs` | `streams_sized_packages_and_judges_installer_replies` | Installer replies | Sized only; capped, overlong, refused, cut. |
| `backend/package_tree.rs` | `a_folder_replaces_nested_mount_targets_in_either_discovery_order` | Mount targets | Folder wins in either order. |
| `backend/package_ws.rs` | `speaks_the_installer_websocket_protocol` | Installer WebSocket | Handshake, masked replies, frames, ready/ack. |
| `backend/shadowmount_transport.rs` | `reply_accepts_exactly_the_byte_limit` | ShadowMount replies | Limit passes; one byte more fails. |
| `backend/tests.rs` | `distinguishes_missing_wrong_and_correct_passwords` | Encrypted archives | Missing, wrong, right password. |
| `backend/tests.rs` | `inspects_and_streams_all_formats_from_open_descriptors` | Archive formats | Every format from open files. |
| `backend/tests.rs` | `rejects_unsafe_metadata_before_writing` | Archive safety | Unsafe paths fail before writes. |
| `backend/tests.rs` | `seven_preserves_recovery_and_trailing_bytes` | 7z extract | Keeps recovery and trailing bytes. |
| `backend/transfer_extract.rs` | `unpacked_format_and_size_must_match_catalog_expectations` | Unpacking | Format and size match catalogue. |
| `crates/orbit-archive/src/seven_header.rs` | `checks_next_header_span_and_crc` | 7z headers | Next-header span and CRC. |
| `xtask/src/archive/tests.rs` | `rar5_quick_open_uses_original_headers` | RAR5 inspect | Original headers. |
| `xtask/src/archive/tests.rs` | `seven_zip_reads_fixed_headers_and_rejects_unsafe_members` | 7z inspect | Fixed headers; bad headers, unsafe members fail. |
| `xtask/src/integration.rs` | `reclaim` | Freeing on a real drive (N) | Too-big package fits a small volume. |
| `xtask/src/host_tests/library_replacement.rs` | `library-replacement` | Replacing a game (N) | Versions, recovery, native removal. |
