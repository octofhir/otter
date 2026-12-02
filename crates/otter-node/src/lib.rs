//! Opt-in Node.js-compatible hosted modules.
//!
//! This crate owns Node-specific module surfaces such as `node:fs` and `fs`.
//! It is intentionally separate from `otter-runtime`: embedders only receive
//! Node compatibility when they depend on this crate and call
//! [`NodeApiBuilderExt::with_node_apis`].
//!
//! # Contents
//! - [`fs`] - permission-gated `node:fs` / `fs` helpers.
//! - [`napi`] - stable Node-API ABI and `.node` dynamic-library loader.
//! - [`HOSTED_MODULES`] - static Node hosted-module specs.
//! - `nodelib` - every builtin implemented in JavaScript, compiled at product
//!   build time from the rows of `builtin_table.rs` by `build/builtins.rs`.
//! - [`NodeApiBuilderExt`] - convenience helper for runtime builders.
//! - [`PlatformWatcher`] - the file watcher `fs.watch` and `otter watch` use.
//!
//! # Invariants
//! - Node modules are opt-in and are not installed by `otter-runtime` itself.
//! - The internal rows — `internal/*` and the `__*` natives — are the
//!   builtins' own dependencies. User code reaches none of them through
//!   `require`, `createRequire`, `require.resolve` or `import`, except the
//!   `internal/*` ones but the realm module under `--expose-internals`, as in
//!   Node.
//! - No builtin is compiled at run time: each links lazily, on first
//!   `require`, from its embedded verified module.
//! - Permission checks happen at the Rust boundary before host resources open.
//! - Native addons require both read and FFI capabilities and expose VM values
//!   through persistent-root-backed ABI handles.
//! - Host state is owned Rust data; no VM values, handles, or contexts are
//!   stored in futures or long-lived module state.
//!
//! # See also
//! - [`otter_runtime::CommonJsAddonLoader`]

pub mod async_hooks;
mod buffer_codec;
pub mod child_process;
pub mod crypto;
pub mod dgram;
pub mod dns;
pub mod error_source_ext;
pub mod fs;
mod fs_binding;
mod fs_cp;
#[cfg(target_os = "macos")]
pub mod fs_events;
mod fs_watch;
pub mod globals;
mod http2_ext;
mod http_scan;
pub mod misc_modules;
pub mod napi;
pub mod net;
mod nodelib;
pub mod os;
pub mod stubs;
mod transport_payload;
mod tty;
pub mod url;
pub mod util;
pub mod zlib_stream;

use otter_runtime::{HostedModule, OtterBuilder, RuntimeBuilder};
use otter_vm::ValueWindow;

/// The file watcher `fs.watch` and `otter watch` use on this platform.
#[cfg(target_os = "macos")]
pub type PlatformWatcher = fs_events::FsEventWatcher;
/// The file watcher `fs.watch` and `otter watch` use on this platform.
#[cfg(not(target_os = "macos"))]
pub type PlatformWatcher = notify::RecommendedWatcher;

/// Active Node-compatible hosted modules in deterministic install order.
pub const HOSTED_MODULES: &[HostedModule] = &[
    HostedModule::cjs_only("node:fs", nodelib::node_fs),
    HostedModule::cjs_only("fs", nodelib::node_fs),
    HostedModule::cjs_only("__fsnative", fs::fs_native_cjs_value),
    HostedModule::cjs_only("node:fs/promises", nodelib::node_fs_promises),
    HostedModule::cjs_only("fs/promises", nodelib::node_fs_promises),
    HostedModule::cjs_only("node:assert", nodelib::node_assert_vendored),
    HostedModule::cjs_only("assert", nodelib::node_assert_vendored),
    HostedModule::cjs_only("node:assert/strict", nodelib::node_assert_strict_vendored),
    HostedModule::cjs_only("assert/strict", nodelib::node_assert_strict_vendored),
    HostedModule::cjs_only("internal/url", nodelib::internal_url),
    HostedModule::cjs_only("internal/test/binding", nodelib::internal_test_binding),
    HostedModule::cjs_only("node:async_hooks", async_hooks::async_hooks_cjs_value),
    HostedModule::cjs_only("async_hooks", async_hooks::async_hooks_cjs_value),
    HostedModule::cjs_only("node:dgram", nodelib::node_dgram),
    HostedModule::cjs_only("dgram", nodelib::node_dgram),
    HostedModule::cjs_only("node:dns", dns::dns_cjs_value),
    HostedModule::cjs_only("dns", dns::dns_cjs_value),
    HostedModule::cjs_only("node:dns/promises", dns::dns_cjs_value),
    HostedModule::cjs_only("dns/promises", dns::dns_cjs_value),
    HostedModule::cjs_only("node:domain", nodelib::node_domain),
    HostedModule::cjs_only("domain", nodelib::node_domain),
    HostedModule::cjs_only("node:console", nodelib::node_console),
    HostedModule::cjs_only("console", nodelib::node_console),
    HostedModule::cjs_only(
        "internal/console/constructor",
        nodelib::internal_console_constructor,
    ),
    HostedModule::cjs_only("internal/console/global", nodelib::internal_console_global),
    HostedModule::cjs_only("internal/cli_table", nodelib::internal_cli_table),
    HostedModule::cjs_only("node:vm", nodelib::node_vm),
    HostedModule::cjs_only("vm", nodelib::node_vm),
    HostedModule::cjs_only("node:process", misc_modules::process_cjs_value),
    HostedModule::cjs_only("process", misc_modules::process_cjs_value),
    HostedModule::cjs_only("node:path", nodelib::node_path),
    HostedModule::cjs_only("path", nodelib::node_path),
    HostedModule::cjs_only("node:path/posix", nodelib::node_path_posix),
    HostedModule::cjs_only("path/posix", nodelib::node_path_posix),
    HostedModule::cjs_only("node:path/win32", nodelib::node_path_win32),
    HostedModule::cjs_only("path/win32", nodelib::node_path_win32),
    HostedModule::cjs_only("node:events", nodelib::node_events_with_process_graft),
    HostedModule::cjs_only("events", nodelib::node_events_with_process_graft),
    HostedModule::new_with_cjs_value("node:os", os::install_os_module, os::os_cjs_value),
    HostedModule::new_with_cjs_value("os", os::install_os_module, os::os_cjs_value),
    HostedModule::cjs_only(
        "internal/modules/esm/loader",
        nodelib::internal_modules_esm_loader,
    ),
    HostedModule::cjs_only(
        "internal/modules/cjs/loader",
        nodelib::internal_modules_cjs_loader,
    ),
    HostedModule::cjs_only(
        "internal/modules/customization_hooks",
        nodelib::internal_modules_customization_hooks,
    ),
    HostedModule::cjs_only(
        "internal/errors/error_source",
        nodelib::internal_errors_error_source,
    ),
    HostedModule::cjs_only("internal/error_serdes", nodelib::internal_error_serdes),
    HostedModule::cjs_only(
        "internal/watch_mode/files_watcher",
        nodelib::internal_watch_mode_files_watcher,
    ),
    HostedModule::cjs_only(
        "internal/process/pre_execution",
        nodelib::internal_process_pre_execution,
    ),
    HostedModule::cjs_only("node:test", nodelib::node_test_vendored),
    HostedModule::cjs_only("node:test/reporters", nodelib::node_test_reporters),
    HostedModule::cjs_only(
        "internal/main/test_runner",
        nodelib::internal_main_test_runner,
    ),
    HostedModule::cjs_only("internal/assert/utils", nodelib::internal_assert_utils),
    HostedModule::cjs_only(
        "internal/assert/assertion_error",
        nodelib::internal_assert_assertion_error,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/assert",
        nodelib::internal_test_runner_assert,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/coverage",
        nodelib::internal_test_runner_coverage,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/harness",
        nodelib::internal_test_runner_harness,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/runner",
        nodelib::internal_test_runner_runner,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/snapshot",
        nodelib::internal_test_runner_snapshot,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/tag_filter",
        nodelib::internal_test_runner_tag_filter,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/test",
        nodelib::internal_test_runner_test,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/tests_stream",
        nodelib::internal_test_runner_tests_stream,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/utils",
        nodelib::internal_test_runner_utils,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/mock/loader",
        nodelib::internal_test_runner_mock_loader,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/mock/mock",
        nodelib::internal_test_runner_mock_mock,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/mock/mock_timers",
        nodelib::internal_test_runner_mock_mock_timers,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/dot",
        nodelib::internal_test_runner_reporter_dot,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/junit",
        nodelib::internal_test_runner_reporter_junit,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/lcov",
        nodelib::internal_test_runner_reporter_lcov,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/rerun",
        nodelib::internal_test_runner_reporter_rerun,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/spec",
        nodelib::internal_test_runner_reporter_spec,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/tap",
        nodelib::internal_test_runner_reporter_tap,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/utils",
        nodelib::internal_test_runner_reporter_utils,
    ),
    HostedModule::cjs_only(
        "internal/test_runner/reporter/v8-serializer",
        nodelib::internal_test_runner_reporter_v8_serializer,
    ),
    HostedModule::cjs_only("node:stream", nodelib::node_stream),
    HostedModule::cjs_only("node:stream/web", nodelib::node_stream_web),
    HostedModule::cjs_only("stream/web", nodelib::node_stream_web),
    HostedModule::cjs_only("node:stream/consumers", nodelib::node_stream_consumers),
    HostedModule::cjs_only("stream/consumers", nodelib::node_stream_consumers),
    HostedModule::cjs_only("node:timers", nodelib::node_timers),
    HostedModule::cjs_only("timers", nodelib::node_timers),
    HostedModule::cjs_only("node:timers/promises", nodelib::node_timers_promises),
    HostedModule::cjs_only("timers/promises", nodelib::node_timers_promises),
    HostedModule::cjs_only("internal/otter/timers", nodelib::internal_otter_timers),
    HostedModule::cjs_only(
        "internal/otter/timers_binding",
        nodelib::internal_otter_timers_binding,
    ),
    HostedModule::cjs_only("internal/priority_queue", nodelib::internal_priority_queue),
    HostedModule::cjs_only("node:readline", nodelib::node_readline),
    HostedModule::cjs_only("readline", nodelib::node_readline),
    HostedModule::cjs_only("node:readline/promises", nodelib::node_readline),
    HostedModule::cjs_only("readline/promises", nodelib::node_readline),
    HostedModule::cjs_only("node:cluster", nodelib::node_cluster),
    HostedModule::cjs_only("cluster", nodelib::node_cluster),
    HostedModule::cjs_only("internal/linkedlist", nodelib::internal_linkedlist),
    HostedModule::cjs_only("internal/util/inspector", nodelib::internal_util_inspector),
    HostedModule::cjs_only("internal/otter/cluster", nodelib::internal_otter_cluster),
    HostedModule::cjs_only("internal/cluster/utils", nodelib::internal_cluster_utils),
    HostedModule::cjs_only("internal/cluster/worker", nodelib::internal_cluster_worker),
    HostedModule::cjs_only(
        "internal/cluster/shared_handle",
        nodelib::internal_cluster_shared_handle,
    ),
    HostedModule::cjs_only(
        "internal/cluster/round_robin_handle",
        nodelib::internal_cluster_round_robin_handle,
    ),
    HostedModule::cjs_only("internal/cluster/child", nodelib::internal_cluster_child),
    HostedModule::cjs_only(
        "internal/cluster/primary",
        nodelib::internal_cluster_primary,
    ),
    HostedModule::cjs_only("node:crypto", nodelib::node_crypto),
    HostedModule::cjs_only("crypto", nodelib::node_crypto),
    HostedModule::cjs_only("__cryptonative", crypto::crypto_native_cjs_value),
    HostedModule::cjs_only("node:zlib", nodelib::node_zlib),
    HostedModule::cjs_only("zlib", nodelib::node_zlib),
    HostedModule::cjs_only("node:perf_hooks", nodelib::node_perf_hooks),
    HostedModule::cjs_only("perf_hooks", nodelib::node_perf_hooks),
    HostedModule::cjs_only("node:v8", nodelib::node_v8),
    HostedModule::cjs_only("v8", nodelib::node_v8),
    HostedModule::cjs_only("node:module", nodelib::node_module),
    HostedModule::cjs_only("module", nodelib::node_module),
    HostedModule::cjs_only(
        "node:diagnostics_channel",
        nodelib::node_diagnostics_channel,
    ),
    HostedModule::cjs_only("diagnostics_channel", nodelib::node_diagnostics_channel),
    HostedModule::cjs_only("stream", nodelib::node_stream),
    HostedModule::cjs_only("node:querystring", nodelib::node_querystring),
    HostedModule::cjs_only("node:constants", nodelib::node_constants),
    HostedModule::cjs_only("constants", nodelib::node_constants),
    HostedModule::cjs_only("querystring", nodelib::node_querystring),
    HostedModule::cjs_only("node:string_decoder", nodelib::node_string_decoder),
    HostedModule::cjs_only("string_decoder", nodelib::node_string_decoder),
    HostedModule::cjs_only(
        "internal/string_decoder_binding",
        nodelib::internal_string_decoder,
    ),
    HostedModule::cjs_only("node:util", nodelib::node_util),
    HostedModule::cjs_only("util", nodelib::node_util),
    HostedModule::cjs_only("node:util/types", util::util_types_cjs_value),
    HostedModule::cjs_only("util/types", util::util_types_cjs_value),
    HostedModule::cjs_only("node:tty", nodelib::node_tty),
    HostedModule::cjs_only("tty", nodelib::node_tty),
    HostedModule::cjs_only("internal/tty", nodelib::internal_tty),
    HostedModule::cjs_only("internal/otter/tty", tty::tty_binding_cjs_value),
    HostedModule::cjs_only("node:net", nodelib::node_net),
    HostedModule::cjs_only("net", nodelib::node_net),
    HostedModule::cjs_only("internal/otter/net", net::net_binding_cjs_value),
    HostedModule::cjs_only("internal/otter/dgram", dgram::dgram_binding_cjs_value),
    HostedModule::cjs_only(
        "internal/otter/zlib",
        zlib_stream::zlib_stream_binding_cjs_value,
    ),
    HostedModule::cjs_only("internal/otter/fs", fs_binding::fs_binding_cjs_value),
    HostedModule::cjs_only(
        "internal/otter/fs_watch",
        fs_watch::fs_watch_binding_cjs_value,
    ),
    HostedModule::cjs_only("internal/otter/stream_wrap", nodelib::internal_stream_wrap),
    HostedModule::cjs_only(
        "internal/otter/stream_handle",
        nodelib::internal_otter_stream_handle,
    ),
    HostedModule::cjs_only("internal/otter/tcp_wrap", nodelib::internal_tcp_wrap),
    HostedModule::cjs_only("internal/otter/pipe_wrap", nodelib::internal_pipe_wrap),
    HostedModule::cjs_only("internal/otter/tty_wrap", nodelib::internal_tty_wrap),
    HostedModule::cjs_only("internal/otter/udp_wrap", nodelib::internal_udp_wrap),
    HostedModule::cjs_only("internal/otter/zlib_handle", nodelib::internal_zlib_handle),
    HostedModule::cjs_only("internal/otter/fs_binding", nodelib::internal_fs_binding),
    HostedModule::cjs_only("internal/otter/fs_dir", nodelib::internal_fs_dir),
    HostedModule::cjs_only("internal/otter/stdio", nodelib::internal_otter_stdio),
    HostedModule::cjs_only("internal/child_process", nodelib::internal_child_process),
    HostedModule::cjs_only(
        "internal/otter/fs_event_wrap",
        nodelib::internal_fs_event_wrap,
    ),
    HostedModule::cjs_only("internal/readline/interface", nodelib::readline_interface),
    HostedModule::cjs_only("internal/readline/callbacks", nodelib::readline_callbacks),
    HostedModule::cjs_only("internal/readline/utils", nodelib::readline_utils),
    HostedModule::cjs_only("internal/repl/history", nodelib::repl_history),
    HostedModule::cjs_only(
        "internal/streams/fast-utf8-stream",
        nodelib::streams_fast_utf8,
    ),
    HostedModule::cjs_only(
        "internal/process/permission",
        nodelib::internal_process_permission,
    ),
    HostedModule::cjs_only("internal/fs/utils", nodelib::fs_utils),
    HostedModule::cjs_only("internal/fs/streams", nodelib::fs_streams),
    HostedModule::cjs_only("internal/fs/promises", nodelib::fs_promises),
    HostedModule::cjs_only("internal/fs/dir", nodelib::fs_dir),
    HostedModule::cjs_only("internal/fs/watchers", nodelib::fs_watchers),
    HostedModule::cjs_only("internal/fs/rimraf", nodelib::fs_rimraf),
    HostedModule::cjs_only(
        "internal/fs/sync_write_stream",
        nodelib::fs_sync_write_stream,
    ),
    HostedModule::cjs_only("internal/fs/glob", nodelib::fs_glob),
    HostedModule::cjs_only("internal/fs/cp/cp", nodelib::fs_cp),
    HostedModule::cjs_only("internal/fs/cp/cp-sync", nodelib::fs_cp_sync),
    HostedModule::cjs_only("internal/fs/read/context", nodelib::fs_read_context),
    HostedModule::cjs_only("internal/fs/recursive_watch", nodelib::fs_recursive_watch),
    HostedModule::cjs_only("internal/dgram", nodelib::internal_dgram),
    HostedModule::cjs_only("internal/otter/cares_wrap", nodelib::internal_cares_wrap),
    HostedModule::cjs_only("internal/otter/ip", nodelib::internal_otter_ip),
    HostedModule::cjs_only("internal/blocklist", nodelib::internal_blocklist),
    HostedModule::cjs_only("internal/socketaddress", nodelib::internal_socketaddress),
    HostedModule::cjs_only(
        "internal/worker/js_transferable",
        nodelib::internal_worker_js_transferable,
    ),
    HostedModule::cjs_only("node:http", nodelib::node_http),
    HostedModule::cjs_only("http", nodelib::node_http),
    HostedModule::cjs_only("node:http2", nodelib::node_http2),
    HostedModule::cjs_only("http2", nodelib::node_http2),
    HostedModule::cjs_only("internal/otter/http2", http2_ext::install),
    HostedModule::cjs_only("node:https", nodelib::node_https),
    HostedModule::cjs_only("https", nodelib::node_https),
    HostedModule::cjs_only("_http_common", nodelib::http_common),
    HostedModule::cjs_only("_http_agent", nodelib::http_agent),
    HostedModule::cjs_only("_http_client", nodelib::http_client),
    HostedModule::cjs_only("_http_incoming", nodelib::http_incoming),
    HostedModule::cjs_only("_http_outgoing", nodelib::http_outgoing),
    HostedModule::cjs_only("_http_server", nodelib::http_server),
    HostedModule::cjs_only("internal/http", nodelib::internal_http),
    HostedModule::cjs_only("internal/http_parser", nodelib::internal_http_parser),
    HostedModule::cjs_only("internal/timers", nodelib::internal_timers),
    HostedModule::cjs_only(
        "internal/otter/timers_lists",
        nodelib::internal_otter_timers_lists,
    ),
    HostedModule::cjs_only("internal/perf/observe", nodelib::internal_perf_observe),
    HostedModule::cjs_only("internal/net", nodelib::internal_net),
    HostedModule::cjs_only(
        "internal/stream_base_commons",
        nodelib::internal_stream_base_commons,
    ),
    HostedModule::cjs_only("internal/constants", nodelib::internal_constants),
    HostedModule::cjs_only("internal/freelist", nodelib::internal_freelist),
    HostedModule::cjs_only("internal/util/parse_args/parse_args", nodelib::parse_args),
    HostedModule::cjs_only("internal/util/parse_args/utils", nodelib::parse_args_utils),
    HostedModule::cjs_only("internal/mime", nodelib::internal_mime),
    HostedModule::cjs_only(
        "internal/deps/minimatch/index",
        nodelib::internal_deps_minimatch,
    ),
    HostedModule::cjs_only(
        "internal/deps/acorn/acorn/dist/acorn",
        nodelib::internal_deps_acorn,
    ),
    HostedModule::cjs_only(
        "internal/otter/error_source",
        error_source_ext::error_source_cjs_value,
    ),
    HostedModule::cjs_only("internal/util/diff", nodelib::internal_util_diff),
    HostedModule::cjs_only("internal/assert/myers_diff", nodelib::internal_myers_diff),
    HostedModule::cjs_only("internal/util/trace_sigint", nodelib::internal_trace_sigint),
    HostedModule::cjs_only("internal/watchdog", nodelib::internal_watchdog),
    HostedModule::new("node:worker_threads", stubs::install_worker_threads),
    HostedModule::new("worker_threads", stubs::install_worker_threads),
    HostedModule::cjs_only("node:buffer", nodelib::node_buffer),
    HostedModule::cjs_only("buffer", nodelib::node_buffer),
    HostedModule::new_with_cjs_value("node:url", url::install_url_module, nodelib::node_url),
    HostedModule::new_with_cjs_value("url", url::install_url_module, nodelib::node_url),
    HostedModule::cjs_only("node:child_process", nodelib::node_child_process),
    HostedModule::cjs_only("child_process", nodelib::node_child_process),
    HostedModule::cjs_only("__cpnative", child_process::child_process_native_cjs_value),
    HostedModule::cjs_only("__bufcodec", buffer_codec::codec_native_cjs_value),
    HostedModule::cjs_only("__httpscan", http_scan::http_scan_cjs_value),
    HostedModule::cjs_only("internal/bootstrap/realm", nodelib::bootstrap_realm),
    HostedModule::cjs_only("internal/util", nodelib::internal_util),
    HostedModule::cjs_only("internal/util/types", nodelib::internal_util_types),
    HostedModule::cjs_only("internal/util/inspect", nodelib::internal_util_inspect),
    HostedModule::cjs_only(
        "internal/util/comparisons",
        nodelib::internal_util_comparisons,
    ),
    HostedModule::cjs_only(
        "internal/source_map/source_map_cache",
        nodelib::internal_source_map_cache,
    ),
    HostedModule::cjs_only("internal/crypto/keys", nodelib::internal_crypto_keys),
    HostedModule::cjs_only("internal/fixed_queue", nodelib::internal_fixed_queue),
    HostedModule::cjs_only("internal/events/symbols", nodelib::internal_events_symbols),
    HostedModule::cjs_only("internal/util/debuglog", nodelib::internal_util_debuglog),
    HostedModule::cjs_only("internal/util/colors", nodelib::internal_util_colors),
    HostedModule::cjs_only("internal/assert", nodelib::internal_assert),
    HostedModule::cjs_only("internal/options", nodelib::internal_options),
    HostedModule::cjs_only("internal/deps/undici/undici", nodelib::internal_deps_undici),
    HostedModule::cjs_only(
        "internal/events/abort_listener",
        nodelib::internal_events_abort_listener,
    ),
    HostedModule::cjs_only(
        "internal/abort_controller",
        nodelib::internal_abort_controller,
    ),
    HostedModule::cjs_only(
        "internal/webstreams/adapters",
        nodelib::internal_webstreams_adapters,
    ),
    HostedModule::cjs_only(
        "internal/webstreams/readablestream",
        nodelib::internal_webstreams_readablestream,
    ),
    HostedModule::cjs_only(
        "internal/webstreams/writablestream",
        nodelib::internal_webstreams_writablestream,
    ),
    HostedModule::cjs_only(
        "internal/webstreams/queuingstrategies",
        nodelib::internal_webstreams_queuingstrategies,
    ),
    HostedModule::cjs_only("internal/event_target", nodelib::internal_event_target),
    HostedModule::cjs_only(
        "internal/v8/startup_snapshot",
        nodelib::internal_v8_startup_snapshot,
    ),
    HostedModule::cjs_only(
        "internal/modules/helpers",
        nodelib::internal_modules_helpers,
    ),
    HostedModule::cjs_only(
        "internal/process/task_queues",
        nodelib::internal_process_task_queues,
    ),
    HostedModule::cjs_only(
        "internal/process/execution",
        nodelib::internal_process_execution,
    ),
    HostedModule::cjs_only(
        "internal/process/warning",
        nodelib::internal_process_warning,
    ),
    HostedModule::cjs_only("internal/otter/natives", util::otter_natives_cjs_value),
    HostedModule::cjs_only("internal/buffer", nodelib::internal_buffer),
    HostedModule::cjs_only("internal/encoding", nodelib::internal_encoding),
    HostedModule::cjs_only("internal/blob", nodelib::internal_blob),
    HostedModule::cjs_only("internal/async_hooks", nodelib::internal_async_hooks),
    HostedModule::cjs_only(
        "internal/async_context_frame",
        nodelib::internal_async_context_frame,
    ),
    HostedModule::cjs_only("internal/errors", nodelib::internal_errors),
    HostedModule::cjs_only("internal/validators", nodelib::internal_validators),
    HostedModule::cjs_only("stream/promises", nodelib::stream_promises),
    HostedModule::cjs_only("node:stream/promises", nodelib::stream_promises),
    HostedModule::cjs_only(
        "internal/streams/add-abort-signal",
        nodelib::streams_add_abort_signal,
    ),
    HostedModule::cjs_only("internal/streams/compose", nodelib::streams_compose),
    HostedModule::cjs_only("internal/streams/destroy", nodelib::streams_destroy),
    HostedModule::cjs_only("internal/streams/duplex", nodelib::streams_duplex),
    HostedModule::cjs_only("internal/streams/duplexify", nodelib::streams_duplexify),
    HostedModule::cjs_only("internal/streams/duplexpair", nodelib::streams_duplexpair),
    HostedModule::cjs_only(
        "internal/streams/end-of-stream",
        nodelib::streams_end_of_stream,
    ),
    HostedModule::cjs_only("internal/streams/from", nodelib::streams_from),
    HostedModule::cjs_only(
        "internal/streams/lazy_transform",
        nodelib::streams_lazy_transform,
    ),
    HostedModule::cjs_only("internal/streams/legacy", nodelib::streams_legacy),
    HostedModule::cjs_only("internal/streams/operators", nodelib::streams_operators),
    HostedModule::cjs_only("internal/streams/passthrough", nodelib::streams_passthrough),
    HostedModule::cjs_only("internal/streams/pipeline", nodelib::streams_pipeline),
    HostedModule::cjs_only("internal/streams/readable", nodelib::streams_readable),
    HostedModule::cjs_only("internal/streams/state", nodelib::streams_state),
    HostedModule::cjs_only("internal/streams/transform", nodelib::streams_transform),
    HostedModule::cjs_only("internal/streams/utils", nodelib::streams_utils),
    HostedModule::cjs_only("internal/streams/writable", nodelib::streams_writable),
    HostedModule::cjs_only("internal/streams/iter/types", nodelib::streams_iter_types),
    HostedModule::cjs_only(
        "internal/streams/iter/classic",
        nodelib::streams_iter_classic,
    ),
    HostedModule::cjs_only("internal/streams/iter/from", nodelib::streams_iter_from),
    HostedModule::cjs_only("internal/streams/iter/utils", nodelib::streams_iter_utils),
    HostedModule::cjs_only(
        "internal/streams/iter/broadcast",
        nodelib::streams_iter_broadcast,
    ),
    HostedModule::cjs_only(
        "internal/streams/iter/consumers",
        nodelib::streams_iter_consumers,
    ),
    HostedModule::cjs_only("internal/streams/iter/duplex", nodelib::streams_iter_duplex),
    HostedModule::cjs_only("internal/streams/iter/pull", nodelib::streams_iter_pull),
    HostedModule::cjs_only("internal/streams/iter/push", nodelib::streams_iter_push),
    HostedModule::cjs_only(
        "internal/streams/iter/ringbuffer",
        nodelib::streams_iter_ringbuffer,
    ),
    HostedModule::cjs_only("internal/streams/iter/share", nodelib::streams_iter_share),
    HostedModule::cjs_only(
        "internal/streams/iter/transform",
        nodelib::streams_iter_transform,
    ),
    HostedModule::cjs_only("zlib/iter", nodelib::zlib_iter),
    HostedModule::cjs_only("node:zlib/iter", nodelib::zlib_iter),
    HostedModule::cjs_only("stream/iter", nodelib::stream_iter),
    HostedModule::cjs_only("node:stream/iter", nodelib::stream_iter),
];

/// Return active Node hosted module installers.
#[must_use]
pub const fn hosted_modules() -> &'static [HostedModule] {
    HOSTED_MODULES
}

/// Builder extension for opting into Node-compatible modules.
pub trait NodeApiBuilderExt: Sized {
    /// Install the active Node-compatible hosted modules.
    fn with_node_apis(self) -> Self;
}

impl NodeApiBuilderExt for RuntimeBuilder {
    fn with_node_apis(self) -> Self {
        self.with_nodejs_modules()
            .commonjs_addon_loader(napi::load_addon)
            .global_installer(globals::node_globals_installer())
            .hosted_modules(HOSTED_MODULES.iter().copied())
    }
}

impl NodeApiBuilderExt for OtterBuilder {
    fn with_node_apis(self) -> Self {
        self.with_nodejs_modules()
            .commonjs_addon_loader(napi::load_addon)
            .global_installer(globals::node_globals_installer())
            .hosted_modules(HOSTED_MODULES.iter().copied())
    }
}

pub(crate) fn type_error(
    name: &'static str,
    reason: impl Into<String>,
) -> otter_runtime::RuntimeNativeError {
    otter_runtime::runtime_type_error(name, reason)
}

/// A `TypeError` carrying Node's `ERR_INVALID_ARG_TYPE` code. Structured: the
/// code rides through the engine and lands as `error.code` on the instance.
pub(crate) fn invalid_arg_type(message: impl Into<String>) -> otter_runtime::RuntimeNativeError {
    otter_vm::NativeError::Coded {
        kind: otter_vm::ErrorKind::TypeError,
        code: "ERR_INVALID_ARG_TYPE",
        message: message.into(),
    }
}

pub(crate) fn arg_string(
    ctx: &otter_runtime::RuntimeNativeCtx<'_>,
    args: &[otter_runtime::RuntimeValue],
    index: usize,
    _name: &'static str,
) -> Result<String, otter_runtime::RuntimeNativeError> {
    Ok(otter_runtime::runtime_arg_to_string(
        ValueWindow::from(args),
        index,
        ctx.heap(),
    ))
}

pub(crate) fn string_value(
    ctx: &mut otter_runtime::RuntimeNativeCtx<'_>,
    value: &str,
) -> Result<otter_runtime::RuntimeValue, otter_runtime::RuntimeNativeError> {
    otter_runtime::runtime_string_value(ctx, value)
}
