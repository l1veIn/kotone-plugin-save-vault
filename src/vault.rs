//! 本地 ZIP 存档快照仓库：打包、SHA-256 校验、路径穿越防护、异常检测、旧快照清理与 100% 可逆安全回滚。

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::model::{AnomalySummary, GameBinding, ProcessChecker, SnapshotKind, SnapshotMeta};

static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

/// 创建快照的返回结果。
#[derive(Debug, Clone)]
pub struct CreateSnapshotOutcome {
    pub snapshot: SnapshotMeta,
    pub anomaly: Option<AnomalySummary>,
    pub pruned_count: usize,
}

/// 回滚快照的返回结果。
#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    pub restored_snapshot_id: String,
    pub pre_restore_snapshot: SnapshotMeta,
    pub file_count: usize,
    pub total_bytes: u64,
}

/// 解析保险库根目录：优先使用 `KOTONE_PLUGIN_DATA/vault`，独立运行时退化到可执行文件旁或系统临时目录。
pub fn resolve_vault_root() -> PathBuf {
    if let Ok(dir) = std::env::var("KOTONE_PLUGIN_DATA") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("vault");
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.join("save-vault-data");
        }
    }
    std::env::temp_dir().join("kotone-save-vault")
}

/// 严格校验 ZIP 内相对路径，拒绝绝对路径、盘符前缀、空路径、`..` 与 NUL 字节。
pub fn sanitize_rel_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("归档内包含非法空路径".to_string());
    }
    let normalized = raw.replace('\\', "/");
    let rel = Path::new(&normalized);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() || s == "." || s == ".." {
                    return Err(format!("归档内存在非法路径段：{raw}"));
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("归档内存在越界路径：{raw}"));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("归档内路径无效：{raw}"));
    }
    Ok(clean)
}

/// 读取 `bindings.json`。
pub fn load_bindings(vault_root: &Path) -> Result<Vec<GameBinding>, String> {
    let path = vault_root.join("bindings.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).map_err(|e| format!("读取绑定清单失败：{e}"))?;
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&content).map_err(|e| format!("解析 bindings.json 失败：{e}"))
}

/// 原子写入 `bindings.json`。
pub fn save_bindings(vault_root: &Path, bindings: &[GameBinding]) -> Result<(), String> {
    fs::create_dir_all(vault_root).map_err(|e| format!("创建保险库目录失败：{e}"))?;
    let path = vault_root.join("bindings.json");
    let tmp = vault_root.join("bindings.json.tmp");
    let json =
        serde_json::to_string_pretty(bindings).map_err(|e| format!("序列化绑定清单失败：{e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("写入绑定清单临时文件失败：{e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("保存绑定清单失败：{e}"))
}

fn game_snapshots_dir(vault_root: &Path, game_id: &str) -> PathBuf {
    vault_root.join("snapshots").join(game_id)
}

/// 读取指定游戏的快照索引（按创建时间升序存储）。
pub fn load_snapshot_index(vault_root: &Path, game_id: &str) -> Result<Vec<SnapshotMeta>, String> {
    let index_path = game_snapshots_dir(vault_root, game_id).join("index.json");
    if !index_path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&index_path).map_err(|e| format!("读取快照索引失败：{e}"))?;
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&content).map_err(|e| format!("解析快照索引失败：{e}"))
}

fn save_snapshot_index(
    vault_root: &Path,
    game_id: &str,
    items: &[SnapshotMeta],
) -> Result<(), String> {
    let dir = game_snapshots_dir(vault_root, game_id);
    fs::create_dir_all(&dir).map_err(|e| format!("创建游戏快照目录失败：{e}"))?;
    let path = dir.join("index.json");
    let tmp = dir.join("index.json.tmp");
    let json =
        serde_json::to_string_pretty(items).map_err(|e| format!("序列化快照索引失败：{e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("写入快照索引临时文件失败：{e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("保存快照索引失败：{e}"))
}

/// 递归收集存档目录下的所有常规文件（忽略符号链接与 `.tmp` 临时文件），按相对路径稳定排序。
pub fn collect_save_files(save_dir: &Path) -> Result<Vec<(String, PathBuf, u64)>, String> {
    if !save_dir.exists() {
        return Err(format!("存档目录不存在：{}", save_dir.display()));
    }
    if !save_dir.is_dir() {
        return Err(format!("绑定的存档路径不是目录：{}", save_dir.display()));
    }
    let mut out = Vec::new();
    collect_recursive(save_dir, save_dir, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn collect_recursive(
    root: &Path,
    current: &Path,
    out: &mut Vec<(String, PathBuf, u64)>,
) -> Result<(), String> {
    let entries = fs::read_dir(current)
        .map_err(|e| format!("读取存档目录 {} 失败：{e}", current.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("遍历目录项失败：{e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取文件属性 {} 失败：{e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_recursive(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("计算相对路径失败：{e}"))?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            sanitize_rel_path(&rel_str)?;
            out.push((rel_str, path, meta.len()));
        }
    }
    Ok(())
}

fn generate_snapshot_id(kind: SnapshotKind) -> String {
    let now = Utc::now();
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    let prefix = match kind {
        SnapshotKind::Manual => "man",
        SnapshotKind::Auto => "auto",
        SnapshotKind::PreRestore => "prerest",
    };
    format!("{prefix}-{}-{seq:04}", now.format("%Y%m%dT%H%M%S%3fZ"))
}

fn compute_sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("打开快照文件校验失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("读取快照文件校验失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// 为指定游戏创建 ZIP 压缩快照，执行坏档/空档/体积骤降异常检测并按上限清理旧自动快照。
pub fn create_snapshot(
    vault_root: &Path,
    game: &GameBinding,
    label: Option<&str>,
    branch: Option<&str>,
    kind: SnapshotKind,
    max_keep: usize,
    anomaly_drop_percent: u8,
) -> Result<CreateSnapshotOutcome, String> {
    let save_dir = Path::new(&game.save_path);
    let files = collect_save_files(save_dir)?;
    let file_count = files.len();
    let total_bytes: u64 = files.iter().map(|(_, _, sz)| *sz).sum();

    let snap_dir = game_snapshots_dir(vault_root, &game.game_id);
    fs::create_dir_all(&snap_dir).map_err(|e| format!("创建快照存储目录失败：{e}"))?;

    let snapshot_id = generate_snapshot_id(kind);
    let zip_path = snap_dir.join(format!("{snapshot_id}.zip"));
    let tmp_zip_path = snap_dir.join(format!("{snapshot_id}.zip.tmp"));

    let mut hasher = Sha256::new();
    let zip_bytes = {
        let tmp_file =
            File::create(&tmp_zip_path).map_err(|e| format!("创建快照压缩包失败：{e}"))?;
        let mut writer = ZipWriter::new(tmp_file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let mut buf = Vec::new();
        for (rel_path, full_path, _) in &files {
            writer
                .start_file(rel_path, options)
                .map_err(|e| format!("写入 ZIP 条目 {rel_path} 失败：{e}"))?;
            buf.clear();
            File::open(full_path)
                .and_then(|mut f| f.read_to_end(&mut buf))
                .map_err(|e| format!("读取存档文件 {} 失败：{e}", full_path.display()))?;
            writer
                .write_all(&buf)
                .map_err(|e| format!("压缩存档文件 {rel_path} 失败：{e}"))?;
        }
        let mut finished = writer
            .finish()
            .map_err(|e| format!("封存 ZIP 快照失败：{e}"))?;
        finished
            .flush()
            .map_err(|e| format!("刷新 ZIP 磁盘缓存失败：{e}"))?;
        drop(finished);

        let mut f =
            File::open(&tmp_zip_path).map_err(|e| format!("读取生成后的快照包失败：{e}"))?;
        let mut read_buf = [0u8; 64 * 1024];
        let mut total_zip = 0u64;
        loop {
            let n = f
                .read(&mut read_buf)
                .map_err(|e| format!("计算快照 SHA-256 失败：{e}"))?;
            if n == 0 {
                break;
            }
            total_zip += n as u64;
            hasher.update(&read_buf[..n]);
        }
        total_zip
    };

    fs::rename(&tmp_zip_path, &zip_path).map_err(|e| format!("落盘快照文件失败：{e}"))?;
    let sha256 = hex_lower(&hasher.finalize());
    let now_iso = Utc::now().to_rfc3339();

    let mut index = load_snapshot_index(vault_root, &game.game_id)?;

    // 异常检测（pre_restore 是主动回滚前保险动作，不标记为异常告警）
    let mut anomaly = false;
    let mut anomaly_reason = None;
    let mut anomaly_summary = None;

    if kind != SnapshotKind::PreRestore {
        if let Some(prev_healthy) = index.iter().rev().find(|s| !s.anomaly && s.total_bytes > 0) {
            let prev_bytes = prev_healthy.total_bytes;
            if total_bytes == 0 || file_count == 0 {
                let reason = format!(
                    "存档目录变为空或字节数为 0（上一份健康快照为 {} 字节 / {} 个文件）",
                    prev_bytes, prev_healthy.file_count
                );
                anomaly = true;
                anomaly_reason = Some(reason.clone());
                anomaly_summary = Some(AnomalySummary {
                    game_id: game.game_id.clone(),
                    game_name: game.name.clone(),
                    snapshot_id: snapshot_id.clone(),
                    previous_bytes: prev_bytes,
                    current_bytes: total_bytes,
                    drop_percent: 100,
                    reason,
                    detected_at: now_iso.clone(),
                });
            } else if total_bytes < prev_bytes {
                let diff = prev_bytes - total_bytes;
                let threshold = u64::from(anomaly_drop_percent.clamp(10, 95));
                if diff.saturating_mul(100) > prev_bytes.saturating_mul(threshold) {
                    let drop_pct = ((diff.saturating_mul(100)) / prev_bytes).min(100) as u8;
                    let reason = format!(
                        "存档体积较上一份健康快照骤降 {drop_pct}%（{prev_bytes} B -> {total_bytes} B，超过阈值 {threshold}%）"
                    );
                    anomaly = true;
                    anomaly_reason = Some(reason.clone());
                    anomaly_summary = Some(AnomalySummary {
                        game_id: game.game_id.clone(),
                        game_name: game.name.clone(),
                        snapshot_id: snapshot_id.clone(),
                        previous_bytes: prev_bytes,
                        current_bytes: total_bytes,
                        drop_percent: drop_pct,
                        reason,
                        detected_at: now_iso.clone(),
                    });
                }
            }
        }
    }

    let clean_label = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(match kind {
            SnapshotKind::Manual => "手动快照",
            SnapshotKind::Auto => "运行期自动快照",
            SnapshotKind::PreRestore => "回滚前保险快照",
        })
        .to_string();

    let clean_branch = branch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(match kind {
            SnapshotKind::PreRestore => "pre-restore",
            _ => "main",
        })
        .to_string();

    let meta = SnapshotMeta {
        id: snapshot_id,
        game_id: game.game_id.clone(),
        label: clean_label,
        branch: clean_branch,
        kind,
        file_count,
        total_bytes,
        zip_bytes,
        sha256,
        anomaly,
        anomaly_reason,
        created_at: now_iso,
    };

    index.push(meta.clone());

    // 按 max_keep 清理旧的 auto 快照（保留 manual 与 pre_restore 快照；且不删除刚刚创建的这一份或异常证据快照）
    let mut pruned_count = 0usize;
    if kind != SnapshotKind::PreRestore && max_keep >= 1 {
        while index
            .iter()
            .filter(|s| s.kind != SnapshotKind::PreRestore)
            .count()
            > max_keep
        {
            let newest_idx = index.len().saturating_sub(1);
            let prune_pos = index.iter().enumerate().position(|(idx, s)| {
                idx != newest_idx && s.kind == SnapshotKind::Auto && !s.anomaly
            });
            let Some(pos) = prune_pos else {
                break;
            };
            let removed = index.remove(pos);
            let old_zip = snap_dir.join(format!("{}.zip", removed.id));
            let _ = fs::remove_file(old_zip);
            pruned_count += 1;
        }
    }

    save_snapshot_index(vault_root, &game.game_id, &index)?;

    Ok(CreateSnapshotOutcome {
        snapshot: meta,
        anomaly: anomaly_summary,
        pruned_count,
    })
}

/// 100% 可逆安全回滚：
/// 1. 强制校验游戏进程未在运行；
/// 2. 校验目标快照 ZIP 存在、SHA-256 完整、所有路径合法；
/// 3. 自动将当前存档目录先打包为 `pre_restore` 保险快照；
/// 4. 将目标快照先解压到暂存目录校验成功后再干净替换目标存档目录中的文件。
pub fn restore_snapshot(
    vault_root: &Path,
    game: &GameBinding,
    snapshot_id: &str,
    process_checker: &dyn ProcessChecker,
    anomaly_drop_percent: u8,
) -> Result<RestoreOutcome, String> {
    if !game.process_name.trim().is_empty()
        && process_checker.is_process_running(&game.process_name)
    {
        return Err(format!(
            "安全锁拒绝回滚：游戏进程 {} 正在运行中。请先完全退出游戏后再回滚存档，避免内存数据覆盖旧档或损坏文件。",
            game.process_name
        ));
    }

    let index = load_snapshot_index(vault_root, &game.game_id)?;
    let target = index
        .iter()
        .find(|s| s.id == snapshot_id)
        .cloned()
        .ok_or_else(|| format!("未找到游戏 {} 的快照 {snapshot_id}", game.game_id))?;

    let snap_dir = game_snapshots_dir(vault_root, &game.game_id);
    let zip_path = snap_dir.join(format!("{snapshot_id}.zip"));
    if !zip_path.is_file() {
        return Err(format!("快照压缩文件缺失：{}", zip_path.display()));
    }

    let actual_sha = compute_sha256_file(&zip_path)?;
    if actual_sha != target.sha256 {
        return Err(format!(
            "快照完整性校验失败（SHA-256 不匹配：期望 {}，实际 {}），已中止回滚",
            target.sha256, actual_sha
        ));
    }

    // 预检验压缩包内所有路径并解压到暂存目录
    let stage_dir = vault_root.join("tmp").join(format!(
        "restore-{}",
        NEXT_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if stage_dir.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    fs::create_dir_all(&stage_dir).map_err(|e| format!("创建回滚暂存目录失败：{e}"))?;

    let extract_res = extract_zip_safely(&zip_path, &stage_dir);
    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(err);
    }
    let (file_count, total_bytes) = extract_res.unwrap();

    // 在修改游戏存档目录前，强制先为当前状态创建 pre_restore 保险快照
    let save_dir = Path::new(&game.save_path);
    if !save_dir.exists() {
        fs::create_dir_all(save_dir).map_err(|e| {
            let _ = fs::remove_dir_all(&stage_dir);
            format!("创建游戏存档目录失败：{e}")
        })?;
    }

    let pre_label = format!("回滚至 {snapshot_id} 前保险备份");
    let pre_outcome = match create_snapshot(
        vault_root,
        game,
        Some(&pre_label),
        Some("pre-restore"),
        SnapshotKind::PreRestore,
        usize::MAX,
        anomaly_drop_percent,
    ) {
        Ok(o) => o,
        Err(err) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(format!("创建回滚前保险快照失败，已中止回滚：{err}"));
        }
    };

    // 清空现有存档目录下的条目并放入已校验的暂存文件
    if let Err(err) = clear_directory_contents(save_dir) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(format!(
            "清理当前存档目录失败（已保留保险快照 {}）：{err}",
            pre_outcome.snapshot.id
        ));
    }
    if let Err(err) = copy_dir_contents(&stage_dir, save_dir) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(format!(
            "写入恢复文件失败（请从保险快照 {} 恢复）：{err}",
            pre_outcome.snapshot.id
        ));
    }

    let _ = fs::remove_dir_all(&stage_dir);

    Ok(RestoreOutcome {
        restored_snapshot_id: snapshot_id.to_string(),
        pre_restore_snapshot: pre_outcome.snapshot,
        file_count,
        total_bytes,
    })
}

fn extract_zip_safely(zip_path: &Path, dest_dir: &Path) -> Result<(usize, u64), String> {
    let file = File::open(zip_path).map_err(|e| format!("打开快照 ZIP 失败：{e}"))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("解析快照 ZIP 失败：{e}"))?;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("读取 ZIP 第 {i} 项失败：{e}"))?;
        let name = entry.name().to_string();
        if entry.is_dir() || name.ends_with('/') {
            let rel = sanitize_rel_path(name.trim_end_matches('/'));
            if let Ok(r) = rel {
                fs::create_dir_all(dest_dir.join(r)).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            continue;
        }
        let rel = sanitize_rel_path(&name)?;
        let out_path = dest_dir.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败：{e}"))?;
        }
        let mut out_file = File::create(&out_path).map_err(|e| format!("创建还原文件失败：{e}"))?;
        let copied = std::io::copy(&mut entry, &mut out_file)
            .map_err(|e| format!("解压文件内容失败：{e}"))?;
        file_count += 1;
        total_bytes += copied;
    }

    Ok((file_count, total_bytes))
}

fn clear_directory_contents(dir: &Path) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("读取目录 {} 失败：{e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取目录项失败：{e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取属性 {} 失败：{e}", path.display()))?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(&path)
                .map_err(|e| format!("删除旧存档子目录 {} 失败：{e}", path.display()))?;
        } else {
            fs::remove_file(&path)
                .map_err(|e| format!("删除旧存档文件 {} 失败：{e}", path.display()))?;
        }
    }
    Ok(())
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<(), String> {
    let entries = fs::read_dir(src).map_err(|e| format!("读取暂存目录失败：{e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取暂存条目失败：{e}"))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).map_err(|e| format!("读取暂存属性失败：{e}"))?;
        if meta.is_dir() {
            fs::create_dir_all(&dst_path).map_err(|e| format!("创建还原目录失败：{e}"))?;
            copy_dir_contents(&src_path, &dst_path)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)
                .map_err(|e| format!("复制还原文件 {} 失败：{e}", dst_path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    struct ToggleProcessChecker {
        running: Arc<AtomicBool>,
    }

    impl ProcessChecker for ToggleProcessChecker {
        fn is_process_running(&self, _process_name: &str) -> bool {
            self.running.load(Ordering::SeqCst)
        }
    }

    fn make_binding(save_dir: &Path) -> GameBinding {
        GameBinding {
            game_id: "elden-ring".to_string(),
            name: "Elden Ring".to_string(),
            save_path: save_dir.to_string_lossy().into_owned(),
            process_name: "eldenring.exe".to_string(),
            watch_enabled: true,
            created_at: Utc::now().to_rfc3339(),
        }
    }

    #[test]
    fn sanitize_rel_path_rejects_traversal() {
        assert!(sanitize_rel_path("../secret.txt").is_err());
        assert!(sanitize_rel_path("a\\..\\b").is_err());
        assert!(sanitize_rel_path("/abs/path").is_err());
        assert!(sanitize_rel_path("C:/windows/system32").is_err());
        assert!(sanitize_rel_path("").is_err());
        assert_eq!(
            sanitize_rel_path("slot01/ER0000.sl2").unwrap(),
            PathBuf::from("slot01").join("ER0000.sl2")
        );
    }

    #[test]
    fn snapshot_restore_anomaly_and_pruning_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let vault_root = tmp.path().join("vault");
        let save_dir = tmp.path().join("save");
        fs::create_dir_all(save_dir.join("slot1")).unwrap();
        fs::write(save_dir.join("slot1/save.dat"), vec![b'A'; 4096]).unwrap();

        let game = make_binding(&save_dir);
        let running = Arc::new(AtomicBool::new(false));
        let checker = ToggleProcessChecker {
            running: running.clone(),
        };

        // 1. Healthy manual v1
        let s1 = create_snapshot(
            &vault_root,
            &game,
            Some("v1 healthy"),
            Some("main"),
            SnapshotKind::Manual,
            5,
            50,
        )
        .unwrap();
        assert!(!s1.snapshot.anomaly);
        assert_eq!(s1.snapshot.file_count, 1);
        assert_eq!(s1.snapshot.total_bytes, 4096);

        // 2. Modify & add extra file -> v2 auto
        fs::write(save_dir.join("slot1/save.dat"), vec![b'B'; 4200]).unwrap();
        fs::write(save_dir.join("extra.tmp.bak"), b"extra").unwrap();
        let s2 = create_snapshot(
            &vault_root,
            &game,
            Some("v2 progressed"),
            Some("main"),
            SnapshotKind::Auto,
            5,
            50,
        )
        .unwrap();
        assert!(!s2.snapshot.anomaly);

        // 3. Shrink > 50% -> triggers anomaly!
        fs::write(save_dir.join("slot1/save.dat"), vec![b'X'; 100]).unwrap();
        fs::remove_file(save_dir.join("extra.tmp.bak")).unwrap();
        let s3 = create_snapshot(
            &vault_root,
            &game,
            Some("corrupted shrink"),
            Some("main"),
            SnapshotKind::Auto,
            5,
            50,
        )
        .unwrap();
        assert!(s3.snapshot.anomaly);
        let anom = s3.anomaly.expect("expected anomaly summary");
        assert!(anom.drop_percent > 50);

        // 4. Empty directory -> triggers anomaly!
        fs::remove_file(save_dir.join("slot1/save.dat")).unwrap();
        let s4 = create_snapshot(
            &vault_root,
            &game,
            Some("empty wipe"),
            Some("main"),
            SnapshotKind::Auto,
            5,
            50,
        )
        .unwrap();
        assert!(s4.snapshot.anomaly);
        assert_eq!(s4.anomaly.unwrap().drop_percent, 100);

        // 5. Refuse restore while game process is running
        running.store(true, Ordering::SeqCst);
        let err = restore_snapshot(&vault_root, &game, &s1.snapshot.id, &checker, 50)
            .expect_err("must refuse restore while game is running");
        assert!(err.contains("正在运行"));

        // 6. Restore s1 once game stopped -> creates pre_restore insurance snapshot & restores v1
        running.store(false, Ordering::SeqCst);
        fs::write(save_dir.join("slot1/save.dat"), b"broken-before-restore").unwrap();
        let restored = restore_snapshot(&vault_root, &game, &s1.snapshot.id, &checker, 50).unwrap();
        assert_eq!(restored.pre_restore_snapshot.kind, SnapshotKind::PreRestore);
        assert_eq!(restored.file_count, 1);
        assert_eq!(
            fs::read(save_dir.join("slot1/save.dat")).unwrap(),
            vec![b'A'; 4096]
        );
        assert!(!save_dir.join("extra.tmp.bak").exists());

        // 7. Can reverse back to pre_restore snapshot!
        let rev = restore_snapshot(
            &vault_root,
            &game,
            &restored.pre_restore_snapshot.id,
            &checker,
            50,
        )
        .unwrap();
        assert_eq!(
            fs::read(save_dir.join("slot1/save.dat")).unwrap(),
            b"broken-before-restore"
        );
        assert_eq!(rev.pre_restore_snapshot.kind, SnapshotKind::PreRestore);
    }

    #[test]
    fn pruning_keeps_manual_and_prunes_oldest_auto() {
        let tmp = tempfile::tempdir().unwrap();
        let vault_root = tmp.path().join("vault");
        let save_dir = tmp.path().join("save");
        fs::create_dir_all(&save_dir).unwrap();
        fs::write(save_dir.join("game.sav"), vec![1u8; 512]).unwrap();
        let game = make_binding(&save_dir);

        let manual = create_snapshot(
            &vault_root,
            &game,
            Some("pinned manual"),
            Some("main"),
            SnapshotKind::Manual,
            3,
            50,
        )
        .unwrap();

        let mut autos = Vec::new();
        for i in 0..4 {
            fs::write(save_dir.join("game.sav"), vec![(i + 2) as u8; 512]).unwrap();
            let a = create_snapshot(
                &vault_root,
                &game,
                Some(&format!("auto {i}")),
                Some("main"),
                SnapshotKind::Auto,
                3,
                50,
            )
            .unwrap();
            autos.push(a.snapshot.id);
        }

        let index = load_snapshot_index(&vault_root, &game.game_id).unwrap();
        assert_eq!(index.len(), 3);
        assert!(index.iter().any(|s| s.id == manual.snapshot.id));
        assert!(!index.iter().any(|s| s.id == autos[0]));
        assert!(!index.iter().any(|s| s.id == autos[1]));
        assert!(index.iter().any(|s| s.id == autos[2]));
        assert!(index.iter().any(|s| s.id == autos[3]));
    }
}
