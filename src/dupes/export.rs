//! CSV export for duplicate scan results:
//! 1. Detail CSV: one row per file copy across all duplicate groups.
//! 2. Folder summary CSV (`<stem>_by_folder.csv`): aggregates duplicate files
//!    per folder along with top partner folders sharing the same duplicates.

use super::{Group, Media, Place};
use crate::tree::fmt_size;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ExportSummary {
    pub detail_path: PathBuf,
    pub folder_path: PathBuf,
    pub groups: usize,
    pub rows: usize,
    pub folders: usize,
}

fn media_label(m: Media) -> &'static str {
    match m {
        Media::Photo => "Photo",
        Media::Raw => "Raw",
        Media::Video => "Video",
        Media::Audio => "Audio",
        Media::Other => "Other",
    }
}

fn parent_dir(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        Some(i) if i > 0 => {
            let dir = &path[..i];
            // Keep trailing slash for Windows drive root like `C:` -> `C:\`
            if dir.len() == 2 && dir.as_bytes()[1] == b':' {
                &path[..=i]
            } else {
                dir
            }
        }
        _ => path,
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn summary_path_for(detail_path: &Path) -> PathBuf {
    let stem = detail_path.file_stem().and_then(|s| s.to_str()).unwrap_or("duplicates");
    let ext = detail_path.extension().and_then(|s| s.to_str()).unwrap_or("csv");
    detail_path.with_file_name(format!("{stem}_by_folder.{ext}"))
}

#[derive(Default)]
struct FolderAgg {
    place: String,
    duplicate_files: usize,
    marked_remove_files: usize,
    kept_files: usize,
    total_bytes: u64,
    reclaimable_bytes: u64,
    categories: HashMap<&'static str, usize>,
    /// Partner folder -> (shared copy count, shared total bytes)
    partners: HashMap<String, (usize, u64)>,
}

/// Writes both the per-file detail CSV at `detail_path` and a folder-level
/// summary CSV next to it (`<stem>_by_folder.csv`).
pub fn export_csv(detail_path: &Path, groups: &[Group], places: &[Place]) -> Result<ExportSummary, String> {
    let folder_path = summary_path_for(detail_path);

    // Sort groups largest-first so the biggest space savers appear at the top.
    let mut order: Vec<usize> = (0..groups.len()).collect();
    order.sort_by(|&a, &b| groups[b].extra().cmp(&groups[a].extra()).then(groups[b].size.cmp(&groups[a].size)).then(groups[a].name.cmp(&groups[b].name)));

    // 1. Detail CSV
    let detail_file = File::create(detail_path).map_err(|e| format!("Failed to create {}: {e}", detail_path.display()))?;
    let mut w = BufWriter::new(detail_file);
    // UTF-8 BOM so Microsoft Excel detects UTF-8 paths cleanly.
    w.write_all(b"\xEF\xBB\xBF").map_err(|e| e.to_string())?;
    writeln!(w, "group_id,category,ext,file_name,size_bytes,size_human,copies_count,reclaimable_bytes,place,folder_path,full_path,modified_date,action,fingerprint")
        .map_err(|e| e.to_string())?;

    let mut rows = 0usize;
    let mut folders: HashMap<String, FolderAgg> = HashMap::new();

    for &gi in &order {
        let g = &groups[gi];
        let cat = media_label(g.media);
        let size_human = fmt_size(g.size);
        let reclaimable = g.extra();
        let copies_count = g.copies.len();

        // Collect unique folders in this group for partner mapping.
        let group_dirs: Vec<String> = {
            let mut seen = HashSet::new();
            g.copies.iter().map(|c| parent_dir(&c.path).to_string()).filter(|d| seen.insert(d.clone())).collect()
        };

        for c in &g.copies {
            let place = places.get(c.place).map(|p| p.label.as_str()).unwrap_or("");
            let dir = parent_dir(&c.path);
            let date = if c.modified.0 == 0 {
                String::new()
            } else {
                format!("{:04}-{:02}-{:02}", c.modified.0, c.modified.1, c.modified.2)
            };
            let action = if c.locked {
                "LOCKED"
            } else if c.protected {
                "PROTECTED"
            } else if c.marked {
                "REMOVE"
            } else {
                "KEEP"
            };

            writeln!(
                w,
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                g.id,
                cat,
                csv_escape(&g.ext),
                csv_escape(c.name()),
                g.size,
                csv_escape(&size_human),
                copies_count,
                reclaimable,
                csv_escape(place),
                csv_escape(dir),
                csv_escape(&c.path),
                date,
                action,
                csv_escape(&g.digest),
            )
            .map_err(|e| e.to_string())?;
            rows += 1;

            let agg = folders.entry(dir.to_string()).or_default();
            if agg.place.is_empty() && !place.is_empty() {
                agg.place = place.to_string();
            }
            agg.duplicate_files += 1;
            agg.total_bytes = agg.total_bytes.saturating_add(g.size);
            if c.marked && !c.shares {
                agg.marked_remove_files += 1;
                agg.reclaimable_bytes = agg.reclaimable_bytes.saturating_add(g.size);
            } else {
                agg.kept_files += 1;
            }
            *agg.categories.entry(cat).or_default() += 1;

            for other_dir in &group_dirs {
                if other_dir != dir {
                    let p = agg.partners.entry(other_dir.clone()).or_default();
                    p.0 += 1;
                    p.1 = p.1.saturating_add(g.size);
                }
            }
        }
    }
    w.flush().map_err(|e| e.to_string())?;

    // 2. Folder Summary CSV
    let mut folder_rows: Vec<(String, FolderAgg)> = folders.into_iter().collect();
    folder_rows.sort_by(|a, b| b.1.total_bytes.cmp(&a.1.total_bytes).then(b.1.duplicate_files.cmp(&a.1.duplicate_files)).then(a.0.cmp(&b.0)));

    let sum_file = File::create(&folder_path).map_err(|e| format!("Failed to create {}: {e}", folder_path.display()))?;
    let mut sw = BufWriter::new(sum_file);
    sw.write_all(b"\xEF\xBB\xBF").map_err(|e| e.to_string())?;
    writeln!(sw, "folder_path,place,duplicate_files,marked_remove_files,kept_files,total_bytes,total_human,reclaimable_bytes,reclaimable_human,categories,duplicated_with_folders")
        .map_err(|e| e.to_string())?;

    for (dir, agg) in &folder_rows {
        let mut cats: Vec<(&&str, &usize)> = agg.categories.iter().collect();
        cats.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let cats_str = cats.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>().join("; ");

        let mut partners: Vec<(&String, &(usize, u64))> = agg.partners.iter().collect();
        partners.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(b.1 .0.cmp(&a.1 .0)).then(a.0.cmp(b.0)));
        let partners_str = partners
            .iter()
            .take(5)
            .map(|(pdir, (cnt, bytes))| format!("{pdir} ({cnt} files, {})", fmt_size(*bytes)))
            .collect::<Vec<_>>()
            .join(" | ");

        writeln!(
            sw,
            "{},{},{},{},{},{},{},{},{},{},{}",
            csv_escape(dir),
            csv_escape(&agg.place),
            agg.duplicate_files,
            agg.marked_remove_files,
            agg.kept_files,
            agg.total_bytes,
            csv_escape(&fmt_size(agg.total_bytes)),
            agg.reclaimable_bytes,
            csv_escape(&fmt_size(agg.reclaimable_bytes)),
            csv_escape(&cats_str),
            csv_escape(&partners_str),
        )
        .map_err(|e| e.to_string())?;
    }
    sw.flush().map_err(|e| e.to_string())?;

    Ok(ExportSummary {
        detail_path: detail_path.to_path_buf(),
        folder_path,
        groups: groups.len(),
        rows,
        folders: folder_rows.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dupes::{apply_rules, mock, Prefer};

    #[test]
    fn exports_detail_and_folder_summary_csv() {
        let dir = std::env::temp_dir().join(format!("sqd-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let places = mock::places();
        let rules = mock::rules();
        let mut groups = mock::groups(places.len());
        for g in &mut groups {
            apply_rules(g, &rules, Prefer::Oldest);
        }

        let detail = dir.join("dupes.csv");
        let summary = export_csv(&detail, &groups, &places).unwrap();
        assert_eq!(summary.groups, groups.len());
        assert!(summary.rows >= groups.len() * 2);
        assert!(summary.folders > 0);
        assert!(summary.detail_path.exists());
        assert!(summary.folder_path.exists());

        let detail_txt = std::fs::read_to_string(&summary.detail_path).unwrap();
        assert!(detail_txt.starts_with("\u{FEFF}group_id,category,ext,file_name"));
        let folder_txt = std::fs::read_to_string(&summary.folder_path).unwrap();
        assert!(folder_txt.starts_with("\u{FEFF}folder_path,place,duplicate_files"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_dir_handles_windows_drive_roots() {
        assert_eq!(parent_dir(r"I:\20260505_001657.mp4"), r"I:\");
        assert_eq!(parent_dir(r"A:\ssd (1)\video.mkv"), r"A:\ssd (1)");
        assert_eq!(parent_dir("/Volumes/T7/a/b.jpg"), "/Volumes/T7/a");
    }
}
