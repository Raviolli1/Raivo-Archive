use std::sync::Arc;

use manifest::{
    parse_ed25519_pubkey, parse_raivo_uri, CuratorInvite, CuratorPack, CuratorSubscription,
    DiscoveredCurator, FederatedSearchResponse, GovernancePolicy, RaivoLink,
};
use reader_core::{
    AppStatusSnapshot, CuratorSyncSummary, PackImportReport, ReaderSearchRequest,
};
use serde::Deserialize;
use tauri::State;

use super::{
    build_starter_catalog_invite, CuratorImportPreview, StarterCatalogInfo, STARTER_CATALOG_ALIAS,
    STARTER_CATALOG_PACK_URL, STARTER_CATALOG_PUBKEY,
};
use crate::sample_library::{bootstrap_sample_public_domain_library, SampleBootstrapResult};
use crate::AppState;

#[derive(Debug, Clone, Deserialize)]
pub struct AddCuratorRequest {
    pub alias: String,
    /// Either a single Ed25519 key (`pk:...`, `ed25519:...`, 64-hex) OR a serialized `GovernancePolicy` JSON string.
    pub key_or_policy: String,
    pub trust_priority: u32,
    pub local_shard_dir: Option<String>,
    #[serde(default)]
    pub nostr_relays: Vec<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
}

#[tauri::command]
pub(crate) fn get_app_status(state: State<'_, AppState>) -> Result<AppStatusSnapshot, String> {
    Ok(state.engine.status_snapshot())
}

#[tauri::command]
pub(crate) fn get_starter_catalog_info(state: State<'_, AppState>) -> Result<StarterCatalogInfo, String> {
    let invite = build_starter_catalog_invite()?;
    let canonical_id = invite.canonical_id().map_err(|e| e.to_string())?;
    let already_subscribed = state.engine.list_curators().iter().any(|c| {
        c.alias == STARTER_CATALOG_ALIAS
            || c.curator_id()
                .map(|id| id == canonical_id)
                .unwrap_or(false)
    });
    Ok(StarterCatalogInfo {
        invite,
        canonical_id,
        pack_url: STARTER_CATALOG_PACK_URL.to_owned(),
        already_subscribed,
    })
}

#[tauri::command]
pub(crate) async fn enable_starter_catalog(
    state: State<'_, AppState>,
) -> Result<CuratorSyncSummary, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let invite = build_starter_catalog_invite()?;
        let alias = invite.alias.clone();
        engine.subscribe_invite(invite).map_err(|e| e.to_string())?;
        match engine.sync_curator(&alias) {
            Ok(st) => Ok(CuratorSyncSummary {
                synced_count: 1,
                failed_count: 0,
                results: vec![st],
            }),
            Err(err) => Ok(CuratorSyncSummary {
                synced_count: 0,
                failed_count: 1,
                results: vec![reader_core::CuratorSyncStatus {
                    alias,
                    curator_id: STARTER_CATALOG_PUBKEY.to_owned(),
                    synced: false,
                    sequence: 0,
                    winning_transport: None,
                    manifest_sha256: None,
                    error: Some(err.to_string()),
                }],
            }),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn sync_curators(state: State<'_, AppState>) -> Result<CuratorSyncSummary, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || engine.sync_curators())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn search_catalog(
    state: State<'_, AppState>,
    request: ReaderSearchRequest,
) -> Result<FederatedSearchResponse, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || engine.search(request).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) fn list_curators(state: State<'_, AppState>) -> Result<Vec<CuratorSubscription>, String> {
    Ok(state.engine.list_curators())
}

#[tauri::command]
pub(crate) fn add_curator_subscription(
    state: State<'_, AppState>,
    req: AddCuratorRequest,
) -> Result<Vec<CuratorSubscription>, String> {
    let trimmed = req.key_or_policy.trim();
    let governance = if trimmed.starts_with('{') {
        let pol: GovernancePolicy = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
        pol.validate().map_err(|e| e.to_string())?;
        pol
    } else {
        let pk = parse_ed25519_pubkey(trimmed).map_err(|e| e.to_string())?;
        GovernancePolicy::single_key(&pk)
    };
    let shard_dir = match req
        .local_shard_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let data_dir = state.engine.data_dir();
            let managed = vec![
                data_dir.join("published_shards"),
                data_dir.join("imported_trackers"),
            ];
            Some(
                state
                    .lock_fs_grants()
                    .verify_read_dir(std::path::Path::new(raw), &managed)?,
            )
        }
        None => None,
    };
    state
        .engine
        .upsert_curator(
            req.alias,
            governance,
            req.trust_priority,
            shard_dir,
            req.nostr_relays,
            req.mirror_urls,
            None,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn remove_curator_subscription(
    state: State<'_, AppState>,
    alias_or_id: String,
) -> Result<Vec<CuratorSubscription>, String> {
    state
        .engine
        .remove_curator(&alias_or_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn take_pending_deep_links(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let mut guard = state.lock_pending_deep_links();
    Ok(std::mem::take(&mut *guard))
}

#[tauri::command]
pub(crate) fn take_pending_open_files(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let mut guard = state.lock_pending_open_files();
    Ok(std::mem::take(&mut *guard))
}

#[tauri::command]
pub(crate) async fn preview_curator_input(
    state: State<'_, AppState>,
    input: String,
) -> Result<CuratorImportPreview, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("Paste a raivo:// invite link, a Curator Pack URL, or Curator Pack JSON.".into());
        }
        if trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("raivo://"))
        {
            match parse_raivo_uri(trimmed).map_err(|e| e.to_string())? {
                RaivoLink::Subscribe(mut invite) => {
                    invite.local_shard_dir = None;
                    let canonical_id = invite.canonical_id().map_err(|e| e.to_string())?;
                    Ok(CuratorImportPreview::SingleInvite {
                        canonical_id,
                        invite,
                    })
                }
                RaivoLink::PackInline(mut pack) => {
                    for c in &mut pack.curators {
                        c.local_shard_dir = None;
                    }
                    Ok(CuratorImportPreview::Pack {
                        source_url: None,
                        pack,
                    })
                }
                RaivoLink::PackUrl { url, .. } => {
                    let mut pack = engine
                        .fetch_curator_pack_url(&url)
                        .map_err(|e| e.to_string())?;
                    for c in &mut pack.curators {
                        c.local_shard_dir = None;
                    }
                    Ok(CuratorImportPreview::Pack {
                        source_url: Some(url),
                        pack,
                    })
                }
            }
        } else if trimmed.starts_with('{') {
            let mut pack = CuratorPack::from_json_str(trimmed).map_err(|e| e.to_string())?;
            for c in &mut pack.curators {
                c.local_shard_dir = None;
            }
            Ok(CuratorImportPreview::Pack {
                source_url: None,
                pack,
            })
        } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let mut pack = engine
                .fetch_curator_pack_url(trimmed)
                .map_err(|e| e.to_string())?;
            for c in &mut pack.curators {
                c.local_shard_dir = None;
            }
            Ok(CuratorImportPreview::Pack {
                source_url: Some(trimmed.to_owned()),
                pack,
            })
        } else {
            Err("Unrecognized format. Paste a raivo://subscribe?... link, a Curator Pack https:// URL, or Curator Pack JSON.".into())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) fn confirm_subscribe_invite(
    state: State<'_, AppState>,
    mut invite: CuratorInvite,
) -> Result<Vec<CuratorSubscription>, String> {
    invite.local_shard_dir = None;
    state
        .engine
        .subscribe_invite(invite)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn confirm_import_curator_pack(
    state: State<'_, AppState>,
    mut pack: CuratorPack,
    selected_canonical_ids: Option<Vec<String>>,
) -> Result<PackImportReport, String> {
    for c in &mut pack.curators {
        c.local_shard_dir = None;
    }
    state
        .engine
        .import_curator_pack(pack, selected_canonical_ids.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn export_curator_invite(
    state: State<'_, AppState>,
    alias_or_id: String,
) -> Result<String, String> {
    state
        .engine
        .export_curator_invite(&alias_or_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn export_curator_pack(
    state: State<'_, AppState>,
    pack_name: String,
    description: Option<String>,
) -> Result<CuratorPack, String> {
    state
        .engine
        .export_curator_pack(pack_name, description)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn list_recommended_curators(state: State<'_, AppState>) -> Result<Vec<DiscoveredCurator>, String> {
    Ok(state.engine.list_recommended_curators())
}

#[tauri::command]
pub(crate) fn subscribe_recommended_curator(
    state: State<'_, AppState>,
    canonical_id: String,
) -> Result<Vec<CuratorSubscription>, String> {
    state
        .engine
        .subscribe_recommended_curator(&canonical_id)
        .map_err(|e| e.to_string())
}


/// First-run convenience command compiling a small local public-domain Phase 3 Tantivy shard
/// + genuine `.epub` and `.pdf` fixtures so new users can test search, reading, and KOReader
/// Wi-Fi Sync immediately without any CLI setup.
#[tauri::command]
pub(crate) async fn seed_sample_catalog(
    state: State<'_, AppState>,
) -> Result<SampleBootstrapResult, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || bootstrap_sample_public_domain_library(&engine))
        .await
        .map_err(|e| e.to_string())?
}

