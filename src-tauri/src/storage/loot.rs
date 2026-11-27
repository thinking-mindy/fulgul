use crate::attacks::bruteforce::jobs::BruteJob;
use crate::attacks::simulator::AttackSession;
use crate::storage::secure;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LootItem {
    pub id: String,
    pub engagement_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub value: String,
    pub target: String,
    pub source: String,
    pub source_id: Option<String>,
    pub severity: String,
    pub tags: Vec<String>,
    pub captured_at: String,
    #[serde(default)]
    pub notes: String,
}

/// Index rows keep metadata only. Secret `value` and `notes` stay in the record file.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct LootIndexEntry {
    id: String,
    engagement_id: Option<String>,
    kind: String,
    title: String,
    target: String,
    source: String,
    source_id: Option<String>,
    severity: String,
    tags: Vec<String>,
    captured_at: String,
}

impl LootIndexEntry {
    fn from_item(item: &LootItem) -> Self {
        Self {
            id: item.id.clone(),
            engagement_id: item.engagement_id.clone(),
            kind: item.kind.clone(),
            title: item.title.clone(),
            target: item.target.clone(),
            source: item.source.clone(),
            source_id: item.source_id.clone(),
            severity: item.severity.clone(),
            tags: item.tags.clone(),
            captured_at: item.captured_at.clone(),
        }
    }
}

async fn storage_root() -> Result<PathBuf, String> {
    crate::storage::json_storage::get_storage_dir().await
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 80
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err("Invalid loot id".to_string());
    }
    Ok(())
}

async fn loot_dir_at(root: &Path) -> Result<PathBuf, String> {
    let dir = root.join("loot");
    secure::ensure_private_dir(&dir).await?;
    Ok(dir)
}

fn index_path(root: &Path) -> PathBuf {
    root.join("loot_index.json")
}

fn item_path(dir: &Path, id: &str) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(dir.join(format!("{id}.json")))
}

fn new_id() -> String {
    format!("loot-{}", chrono::Utc::now().timestamp_millis())
}

async fn load_index_from(root: &Path) -> Result<Vec<LootIndexEntry>, String> {
    secure::ensure_private_dir(root).await?;
    let path = index_path(root);
    if secure::is_symlink(&path) {
        return Err(format!("refusing symlink at {}", path.display()));
    }
    if !secure::is_regular_file(&path) {
        return Ok(Vec::new());
    }

    let content = secure::read_private(&path).await?;
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }
    let raw: Vec<Value> = serde_json::from_str(&content)
        .map_err(|err| format!("Failed to parse loot index: {err}"))?;

    let mut entries = Vec::with_capacity(raw.len());
    let mut migrated = false;
    for value in raw {
        let had_secret = value.get("value").is_some() || value.get("notes").is_some();
        if had_secret {
            if let Ok(item) = serde_json::from_value::<LootItem>(value.clone()) {
                let dir = loot_dir_at(root).await?;
                let record = item_path(&dir, &item.id)?;
                if secure::is_symlink(&record) {
                    return Err(format!("refusing symlink at {}", record.display()));
                }
                if !secure::is_regular_file(&record) {
                    save_item_file_at(root, &item).await?;
                }
            } else if value.get("value").is_some() {
                return Err(
                    "Refusing to rewrite loot index because a secret could not be moved into its record"
                        .to_string(),
                );
            }
            migrated = true;
        }
        let entry = serde_json::from_value::<LootIndexEntry>(value)
            .map_err(|err| format!("Failed to parse loot index: {err}"))?;
        validate_id(&entry.id)?;
        entries.push(entry);
    }

    if migrated {
        save_index_at(root, &entries).await?;
    }
    Ok(entries)
}

async fn load_index() -> Result<Vec<LootIndexEntry>, String> {
    let root = storage_root().await?;
    load_index_from(&root).await
}

pub async fn migrate_legacy_index() -> Result<(), String> {
    let _ = load_index().await?;
    Ok(())
}

async fn save_index_at(root: &Path, entries: &[LootIndexEntry]) -> Result<(), String> {
    let path = index_path(root);
    if secure::is_symlink(&path) {
        return Err(format!("refusing symlink at {}", path.display()));
    }
    let content = serde_json::to_string_pretty(entries)
        .map_err(|err| format!("Failed to serialize loot index: {err}"))?;
    secure::write_private(&path, &content).await
}

async fn save_item_file_at(root: &Path, item: &LootItem) -> Result<(), String> {
    let dir = loot_dir_at(root).await?;
    let path = item_path(&dir, &item.id)?;
    if secure::is_symlink(&path) {
        return Err(format!("refusing symlink at {}", path.display()));
    }
    let content = serde_json::to_string_pretty(item)
        .map_err(|err| format!("Failed to serialize loot item: {err}"))?;
    secure::write_private(&path, &content).await
}

async fn source_exists(source_id: &str) -> Result<bool, String> {
    let items = load_index().await?;
    Ok(items
        .iter()
        .any(|item| item.source_id.as_deref() == Some(source_id)))
}

pub async fn add_loot_item(item: LootItem) -> Result<LootItem, String> {
    validate_id(&item.id)?;
    let root = storage_root().await?;
    if let Some(ref sid) = item.source_id {
        if source_exists(sid).await? {
            let entries = load_index_from(&root).await?;
            if let Some(existing) = entries
                .iter()
                .find(|entry| entry.source_id.as_deref() == Some(sid.as_str()))
            {
                return get_loot_item_from(&root, &existing.id).await;
            }
        }
    }

    save_item_file_at(&root, &item).await?;
    let mut index = load_index_from(&root).await?;
    index.insert(0, LootIndexEntry::from_item(&item));
    if index.len() > 1000 {
        let removed: Vec<_> = index.drain(1000..).map(|entry| entry.id).collect();
        let dir = loot_dir_at(&root).await?;
        for id in removed {
            if let Ok(path) = item_path(&dir, &id) {
                if !secure::is_symlink(&path) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
        }
    }
    save_index_at(&root, &index).await?;
    Ok(item)
}

pub async fn list_loot(
    engagement_id: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<LootItem>, String> {
    let root = storage_root().await?;
    let mut entries = load_index_from(&root).await?;
    if let Some(eid) = engagement_id.filter(|value| !value.is_empty()) {
        entries.retain(|entry| entry.engagement_id.as_deref() == Some(eid.as_str()));
    }
    if let Some(kind) = kind.filter(|value| !value.is_empty() && value != "all") {
        entries.retain(|entry| entry.kind == kind);
    }
    let cap = limit.unwrap_or(500);
    entries.truncate(cap);

    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        match get_loot_item_from(&root, &entry.id).await {
            Ok(item) => items.push(item),
            Err(err) if err.contains("symlink") => return Err(err),
            Err(_) => continue,
        }
    }
    Ok(items)
}

async fn get_loot_item_from(root: &Path, id: &str) -> Result<LootItem, String> {
    let dir = loot_dir_at(root).await?;
    let path = item_path(&dir, id)?;
    if !secure::is_regular_file(&path) {
        if secure::is_symlink(&path) {
            return Err(format!("refusing symlink at {}", path.display()));
        }
        return Err("Loot item not found".to_string());
    }
    let content = secure::read_private(&path).await?;
    serde_json::from_str(&content).map_err(|err| format!("Failed to parse loot item: {err}"))
}

pub async fn get_loot_item(id: &str) -> Result<LootItem, String> {
    let root = storage_root().await?;
    get_loot_item_from(&root, id).await
}

pub async fn update_loot_item(item: LootItem) -> Result<LootItem, String> {
    validate_id(&item.id)?;
    let root = storage_root().await?;
    save_item_file_at(&root, &item).await?;
    let mut index = load_index_from(&root).await?;
    if let Some(slot) = index.iter_mut().find(|entry| entry.id == item.id) {
        *slot = LootIndexEntry::from_item(&item);
    } else {
        index.insert(0, LootIndexEntry::from_item(&item));
    }
    save_index_at(&root, &index).await?;
    Ok(item)
}

pub async fn delete_loot_item(id: &str) -> Result<(), String> {
    validate_id(id)?;
    let root = storage_root().await?;
    let dir = loot_dir_at(&root).await?;
    let path = item_path(&dir, id)?;
    if secure::is_symlink(&path) {
        return Err(format!("refusing symlink at {}", path.display()));
    }
    if secure::is_regular_file(&path) {
        tokio::fs::remove_file(&path)
            .await
            .map_err(|err| format!("Failed to delete loot item: {err}"))?;
    }
    let mut index = load_index_from(&root).await?;
    index.retain(|entry| entry.id != id);
    save_index_at(&root, &index).await
}

pub async fn capture_from_brute_job(job: &BruteJob) -> Result<(), String> {
    let result = match &job.result {
        Some(r) if r.success => r,
        _ => return Ok(()),
    };

    let engagement_id = crate::storage::engagements::active_engagement_id().await;
    let value = result
        .credential
        .clone()
        .or_else(|| {
            Some(format!(
                "{}:{}",
                result.username.as_deref().unwrap_or("?"),
                result.password.as_deref().unwrap_or("?")
            ))
        })
        .unwrap_or_else(|| result.message.clone());

    let item = LootItem {
        id: new_id(),
        engagement_id,
        kind: "credential".to_string(),
        title: format!("{} credential — {}", job.kind.to_uppercase(), job.target),
        value,
        target: job.target.clone(),
        source: format!("{}_brute", job.kind),
        source_id: Some(job.job_id.clone()),
        severity: "critical".to_string(),
        tags: vec![
            "auto-capture".to_string(),
            job.kind.clone(),
            "credential".to_string(),
        ],
        captured_at: job
            .finished_at
            .clone()
            .unwrap_or_else(|| job.started_at.clone()),
        notes: result.message.clone(),
    };
    let _ = add_loot_item(item).await?;
    Ok(())
}

pub async fn capture_from_attack_session(session: &AttackSession) -> Result<(), String> {
    if session.flags_captured.is_empty() {
        return Ok(());
    }

    let engagement_id = crate::storage::engagements::active_engagement_id().await;
    for flag in &session.flags_captured {
        let source_id = format!("{}-{}", session.session_id, flag);
        let item = LootItem {
            id: new_id(),
            engagement_id: engagement_id.clone(),
            kind: "flag".to_string(),
            title: format!("Flag — {}", session.scenario_id),
            value: flag.clone(),
            target: session.scenario_id.clone(),
            source: "attack_lab".to_string(),
            source_id: Some(source_id),
            severity: "high".to_string(),
            tags: vec![
                "auto-capture".to_string(),
                "flag".to_string(),
                session.scenario_id.clone(),
            ],
            captured_at: session
                .end_time
                .clone()
                .unwrap_or_else(|| session.start_time.clone()),
            notes: format!("Captured during attack lab session {}", session.session_id),
        };
        let _ = add_loot_item(item).await?;
    }
    Ok(())
}

pub async fn add_manual_loot(
    kind: String,
    title: String,
    value: String,
    target: String,
    notes: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<LootItem, String> {
    let engagement_id = crate::storage::engagements::active_engagement_id().await;
    let item = LootItem {
        id: new_id(),
        engagement_id,
        kind,
        title,
        value,
        target,
        source: "manual".to_string(),
        source_id: None,
        severity: "medium".to_string(),
        tags: tags.unwrap_or_else(|| vec!["manual".to_string()]),
        captured_at: chrono::Utc::now().to_rfc3339(),
        notes: notes.unwrap_or_default(),
    };
    add_loot_item(item).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn index_json_omits_secret_fields() {
        let item = LootItem {
            id: "loot-1".to_string(),
            engagement_id: None,
            kind: "credential".to_string(),
            title: "synthetic".to_string(),
            value: "CANARY-loot-secret".to_string(),
            target: "lab".to_string(),
            source: "manual".to_string(),
            source_id: None,
            severity: "high".to_string(),
            tags: vec!["manual".to_string()],
            captured_at: "2026-11-01T00:00:00Z".to_string(),
            notes: "note CANARY-loot-secret".to_string(),
        };
        let json = serde_json::to_string(&LootIndexEntry::from_item(&item)).unwrap();
        assert!(!json.contains("CANARY-loot-secret"));
        assert!(!json.contains("\"value\""));
        assert!(!json.contains("\"notes\""));
    }

    #[cfg(unix)]
    #[test]
    fn legacy_index_migrates_secret_out_and_locks_down_files() {
        let rt = runtime();
        rt.block_on(async {
            let root = std::env::temp_dir().join(format!(
                "fulgul-loot-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_millis()
            ));
            let _ = tokio::fs::remove_dir_all(&root).await;
            tokio::fs::create_dir_all(&root).await.unwrap();
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

            let legacy = r#"[
              {
                "id": "loot-1",
                "engagementId": null,
                "kind": "credential",
                "title": "synthetic",
                "value": "CANARY-loot-secret",
                "target": "lab",
                "source": "manual",
                "sourceId": null,
                "severity": "high",
                "tags": ["manual"],
                "capturedAt": "2026-11-01T00:00:00Z",
                "notes": "note CANARY-loot-secret"
              }
            ]"#;
            let index = root.join("loot_index.json");
            std::fs::write(&index, legacy).unwrap();
            std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o644)).unwrap();

            let entries = load_index_from(&root).await.unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].title, "synthetic");

            let index_after = std::fs::read_to_string(&index).unwrap();
            assert!(
                !index_after.contains("CANARY-loot-secret"),
                "index still contains the secret: {index_after}"
            );
            assert!(!index_after.contains("\"value\""));
            assert!(!index_after.contains("\"notes\""));

            let record = std::fs::read_to_string(root.join("loot").join("loot-1.json")).unwrap();
            assert!(record.contains("CANARY-loot-secret"));

            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&root), 0o700);
            assert_eq!(mode(&root.join("loot")), 0o700);
            assert_eq!(mode(&index), 0o600);
            assert_eq!(mode(&root.join("loot").join("loot-1.json")), 0o600);

            let _ = tokio::fs::remove_dir_all(&root).await;
        });
    }
}
