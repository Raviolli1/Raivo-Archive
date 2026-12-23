pub(crate) mod catalog;
pub(crate) mod library;
pub(crate) mod seedbox;
pub(crate) mod sources;
pub(crate) mod sync_system;

use manifest::{parse_ed25519_pubkey, CuratorInvite, CuratorPack, GovernancePolicy, BEP44_DEFAULT_SALT};
use serde::{Deserialize, Serialize};

/// Opt-in, 1-click removable Public-Domain & Open-Access Starter Catalog
/// (Project Gutenberg + Internet Archive BitTorrent Swarms + OAPEN Academic OA + arXiv STEM + Standard Ebooks).
pub const STARTER_CATALOG_ALIAS: &str = "Raivo Public-Domain Starter";
pub const STARTER_CATALOG_PUBKEY: &str =
    "pk:u1cpjn9r74oij38hfxq4jgqq8t6uumfmnp1qunrcormpax7imw5o";
pub const STARTER_CATALOG_MIRROR_URL: &str =
    "https://raviolli1.github.io/Raivo-Archive/catalog";
pub const STARTER_CATALOG_PACK_URL: &str =
    "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json";


/// Metadata exposed to the UI for the opt-in, 1-click removable Public-Domain Starter Catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarterCatalogInfo {
    pub invite: CuratorInvite,
    pub canonical_id: String,
    pub pack_url: String,
    pub already_subscribed: bool,
}

/// Builds the verified opt-in [`CuratorInvite`] for the Raivo Public-Domain Starter Catalog.
pub fn build_starter_catalog_invite() -> Result<CuratorInvite, String> {
    let pk = parse_ed25519_pubkey(STARTER_CATALOG_PUBKEY).map_err(|e| e.to_string())?;
    Ok(CuratorInvite {
        alias: STARTER_CATALOG_ALIAS.to_owned(),
        governance: GovernancePolicy::single_key(&pk),
        description: Some(
            "Opt-in public-domain & open-access starter catalog (Project Gutenberg EPUBs, Internet Archive BitTorrent swarms, OAPEN open-access academic books, arXiv STEM PDFs, and Standard Ebooks). Hosted as static 128 KiB verified chunks — 1-click removable anytime."
                .to_owned(),
        ),
        trust_priority: 75,
        dht_salt: BEP44_DEFAULT_SALT.to_owned(),
        nostr_relays: Vec::new(),
        mirror_urls: vec![STARTER_CATALOG_MIRROR_URL.to_owned()],
        local_shard_dir: None,
    })
}

/// Preview payload returned to the UI confirmation modal before subscribing to an invite or pack.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CuratorImportPreview {
    SingleInvite {
        canonical_id: String,
        invite: CuratorInvite,
    },
    Pack {
        source_url: Option<String>,
        pack: CuratorPack,
    },
}
