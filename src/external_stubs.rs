//! External stub directory scanning and index building.
//!
//! This module scans directories listed in `[stubs] paths` from
//! `.phpantom.toml` for `.php` files and builds name-to-path indices
//! for classes, functions, and constants. The indices are stored on
//! [`Backend`](crate::Backend) and consulted during resolution as a
//! source between user code and the embedded phpstorm-stubs.
//!
//! ## Design
//!
//! Scanning is **eager** (runs at init time) but parsing is **lazy**
//! (deferred to first access). The byte-level scanner in
//! [`classmap_scanner`] extracts symbol names from PHP files without a
//! full AST parse, which is fast enough for the hundreds of stub files
//! a typical WordPress or Swoole stub package contains. Individual
//! files are parsed on demand via [`Backend::parse_and_cache_file`]
//! when a symbol is actually referenced.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::classmap_scanner;

/// A batch of scan results from parallel processing.
#[derive(Default)]
struct ScanBatch {
    entries: Vec<ScanEntry>,
}

/// Symbols discovered in a single PHP file.
struct ScanEntry {
    path: PathBuf,
    classes: Vec<String>,
    functions: Vec<String>,
    constants: Vec<String>,
}

/// Scan external stub directories and populate the three index maps.
///
/// For each path in `stubs_paths`:
///   1. Resolve relative paths against `workspace_root`.
///   2. Walk the directory recursively for `.php` files.
///   3. Run the byte-level `find_symbols` scanner on each file.
///   4. Insert discovered names into the corresponding index map
///      (skip-if-present so higher-priority sources are not overwritten).
///
/// The three index maps are populated in-place via mutable references.
pub fn scan_external_stub_dirs(
    stubs_paths: &[String],
    workspace_root: &Path,
    class_index: &mut HashMap<String, PathBuf>,
    function_index: &mut HashMap<String, PathBuf>,
    constant_index: &mut HashMap<String, PathBuf>,
) {
    for raw_path in stubs_paths {
        if raw_path.trim().is_empty() {
            continue;
        }
        let dir = if Path::new(raw_path).is_absolute() {
            PathBuf::from(raw_path)
        } else {
            workspace_root.join(raw_path)
        };

        if !dir.is_dir() {
            continue;
        }

        scan_single_stub_dir(&dir, class_index, function_index, constant_index);
    }
}

/// Recursively scan a single directory for `.php` files and extract
/// symbols into the three index maps.
///
/// Uses the `ignore` crate for gitignore-aware traversal (consistent
/// with the workspace scanner). Hidden directories (`.git`, `.idea`,
/// etc.) are skipped automatically.
fn scan_single_stub_dir(
    dir: &Path,
    class_index: &mut HashMap<String, PathBuf>,
    function_index: &mut HashMap<String, PathBuf>,
    constant_index: &mut HashMap<String, PathBuf>,
) {
    use ignore::WalkBuilder;

    let walker = WalkBuilder::new(dir)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .hidden(true)
        .parents(true)
        .ignore(true)
        .build();

    let mut php_files: Vec<PathBuf> = Vec::new();
    for entry in walker.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "php") {
            php_files.push(path.to_path_buf());
        }
    }

    if php_files.is_empty() {
        return;
    }

    // Scan files in parallel for symbols.
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(php_files.len());

    if n_threads <= 1 || php_files.len() <= 4 {
        // Sequential scan for small batches.
        for path in &php_files {
            scan_file_into_indices(path, class_index, function_index, constant_index);
        }
    } else {
        let chunk_size = php_files.len().div_ceil(n_threads);
        let results: Vec<ScanBatch> = std::thread::scope(|s| {
            let handles: Vec<_> = php_files
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut batch = ScanBatch::default();
                        for path in chunk {
                            if let Ok(content) = std::fs::read(path) {
                                if content.is_empty() {
                                    continue;
                                }
                                let scan = classmap_scanner::find_symbols(&content);
                                if !scan.classes.is_empty()
                                    || !scan.functions.is_empty()
                                    || !scan.constants.is_empty()
                                {
                                    batch.entries.push(ScanEntry {
                                        path: path.clone(),
                                        classes: scan.classes,
                                        functions: scan.functions,
                                        constants: scan.constants,
                                    });
                                }
                            }
                        }
                        batch
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });

        for batch in results {
            for entry in batch.entries {
                for fqn in entry.classes {
                    class_index
                        .entry(fqn)
                        .or_insert_with(|| entry.path.clone());
                }
                for fqn in entry.functions {
                    function_index
                        .entry(fqn)
                        .or_insert_with(|| entry.path.clone());
                }
                for name in entry.constants {
                    constant_index
                        .entry(name)
                        .or_insert_with(|| entry.path.clone());
                }
            }
        }
    }
}

/// Scan a single file and insert discovered symbols into the index maps.
fn scan_file_into_indices(
    path: &Path,
    class_index: &mut HashMap<String, PathBuf>,
    function_index: &mut HashMap<String, PathBuf>,
    constant_index: &mut HashMap<String, PathBuf>,
) {
    let Ok(content) = std::fs::read(path) else {
        return;
    };
    if content.is_empty() {
        return;
    }

    let scan = classmap_scanner::find_symbols(&content);
    for fqn in scan.classes {
        class_index.entry(fqn).or_insert_with(|| path.to_path_buf());
    }
    for fqn in scan.functions {
        function_index
            .entry(fqn)
            .or_insert_with(|| path.to_path_buf());
    }
    for name in scan.constants {
        constant_index
            .entry(name)
            .or_insert_with(|| path.to_path_buf());
    }
}
