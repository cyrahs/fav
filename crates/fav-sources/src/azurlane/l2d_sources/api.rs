//! l2d.su's catalog API, which the site reads since 2026-12-07.
//!
//! `GET https://api.l2d.su/api/catalogs/azurlane/<region>` is the ship index in plain JSON:
//! every ship (`shipGroupId`, names, `defaultSkinId`) and its skins (`id`, names, `modelType`
//! for a Live2D or spine skin, the shipyard icon). It names no model, painting or voice
//! file: those come from one skin at a time, `.../<region>/skins/<skin id>?revision=<the
//! index's catalogRevision>`, whose `ship.skins` holds that one skin with everything the
//! hashed /al/ build's index and per-ship detail carried (`model.path`, `assetPaths` with the
//! painting layer index and faces, `words` with voice paths), all below
//! `https://static.l2d.online/` and in the same AZP2 envelopes.
//!
//! The crawler fetches each ship's skins, merges them into one per-ship detail
//! (`{"ship": {..., "skins": [...]}}`, the shape the stored details always had), and builds
//! the index the parsers know from those details ([`l2d_su_api_index_payload`]).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::BuildHasher;

use fav_core::pyjson::{Dict, DumpOptions, Value};
use sha2::{Digest, Sha256};

use super::model::{L2DSuIndexData, L2DSuSourceSnapshot, SourceFetchMetadata, SourceSnapshotError};
use super::parse::{decode_json_object, parse_l2d_su_ship_index};
use super::{optional_str, plain_int, schema_error};
use crate::PyError;

/// The prefix of a stored detail's fingerprint when it was merged from the catalog API, so a
/// detail stored from the older per-ship files never passes for a current one.
pub const API_DETAIL_FINGERPRINT_PREFIX: &str = "api1:";

/// A catalog API index: the payload and its ships.
#[derive(Debug, Clone)]
pub struct L2DSuApiIndex {
    pub payload: Dict,
    pub ships: Vec<Dict>,
}

impl L2DSuApiIndex {
    /// `catalogRevision`, which each skin request names.
    pub fn revision(&self) -> String {
        optional_str(&self.payload, "catalogRevision")
    }
}

/// Parse a catalog API index (`{"locale", "version", "catalogRevision", "ships": [...]}`).
pub fn parse_l2d_su_api_index(source: &str) -> Result<L2DSuApiIndex, PyError> {
    let payload = decode_json_object(source, "l2d.su catalog index")?;
    let Some(Value::List(items)) = payload.get("ships") else {
        return Err(schema_error("l2d.su catalog index must contain a ships list"));
    };
    let mut ships = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Dict(ship) = item else {
            return Err(schema_error(format!("l2d.su catalog ships[{index}] must be an object")));
        };
        if plain_int(ship.get("shipGroupId")).is_none() {
            return Err(schema_error(format!(
                "l2d.su catalog ships[{index}].shipGroupId must be an integer"
            )));
        }
        ships.push(ship.clone());
    }
    Ok(L2DSuApiIndex { payload, ships })
}

/// A ship's id in the catalog index.
pub fn api_ship_id(ship: &Dict) -> i128 {
    plain_int(ship.get("shipGroupId")).unwrap_or_default()
}

/// The skin ids a catalog index entry lists, in order.
pub fn api_ship_skin_ids(ship: &Dict) -> Vec<i128> {
    match ship.get("skins") {
        Some(Value::List(skins)) => skins
            .iter()
            .filter_map(Value::as_dict)
            .filter_map(|skin| plain_int(skin.get("id")))
            .collect(),
        _ => Vec::new(),
    }
}

/// The skins a catalog index entry lists, in order.
pub fn api_ship_skins(ship: &Dict) -> Vec<Dict> {
    match ship.get("skins") {
        Some(Value::List(skins)) => skins.iter().filter_map(Value::as_dict).cloned().collect(),
        _ => Vec::new(),
    }
}

/// Marks a skin built from the index entry and the archive instead of its detail.
pub const API_ARCHIVED_SKIN_MARK: &str = "favArchived";

/// A skin whose every model is already archived for good (`archived`: model type, as
/// `ModelKind::as_str`, to the URL it was archived from), built from its index entry without
/// asking for its detail: the catalog entries it yields are pinned to the archive anyway, and
/// the skin-detail API allows only so many requests. `None` when a model it yields (its
/// painting, and its Live2D or spine model) is not archived.
pub fn api_archived_skin_stub<S: BuildHasher>(index_skin: &Dict, archived: &HashMap<String, String, S>) -> Option<Dict> {
    let painting = archived.get("painting")?;
    let kind = optional_str(index_skin, "modelType");
    let model = match kind.as_str() {
        "live2d" | "spine" => Some(archived.get(kind.as_str())?),
        _ => None,
    };
    let mut skin = index_skin.clone();
    skin.insert("directResources", Value::Bool(true));
    skin.insert(API_ARCHIVED_SKIN_MARK, Value::Bool(true));
    let mut paths = Dict::new();
    paths.insert("paintingPaths", Value::List(vec![Value::Str(painting.clone())]));
    skin.insert("assetPaths", Value::Dict(paths));
    if let Some(path) = model {
        let mut entry = Dict::new();
        entry.insert("type", Value::Str(kind.clone()));
        entry.insert("path", Value::Str(path.clone()));
        skin.insert("model", Value::Dict(entry));
    }
    Some(skin)
}

/// The fingerprint a merged detail is stored under: the ship's index entry, which carries a
/// new icon hash or a new skin whenever the site changes the ship.
pub fn api_ship_fingerprint(ship: &Dict) -> String {
    let text = fav_core::pyjson::dumps(&Value::Dict(ship.clone()), &DumpOptions::hash()).unwrap_or_default();
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(API_DETAIL_FINGERPRINT_PREFIX.len() + 64);
    hex.push_str(API_DETAIL_FINGERPRINT_PREFIX);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The skin a skin detail payload describes (`ship.skins[0]` with the requested id).
pub fn parse_l2d_su_api_skin(source: &str, skin_id: i128) -> Result<(Dict, Dict), PyError> {
    let payload = decode_json_object(source, "l2d.su skin detail")?;
    let Some(Value::Dict(ship)) = payload.get("ship") else {
        return Err(schema_error("l2d.su skin detail must contain a ship object"));
    };
    let Some(Value::List(skins)) = ship.get("skins") else {
        return Err(schema_error("l2d.su skin detail must contain a skins list"));
    };
    let skin = skins
        .iter()
        .filter_map(Value::as_dict)
        .find(|skin| plain_int(skin.get("id")) == Some(skin_id))
        .ok_or_else(|| schema_error(format!("l2d.su skin detail does not describe skin {skin_id}")))?;
    Ok((ship.clone(), skin.clone()))
}

/// The per-ship detail merged from the index entry and its skins' details, in the shape the
/// stored details have always had. `class_name` keeps a class the older detail named.
pub fn merge_l2d_su_api_ship_detail(index_ship: &Dict, skins: Vec<Dict>, revision: &str, region: &str, class_name: &str) -> Dict {
    let mut ship = Dict::new();
    for (key, value) in index_ship.iter() {
        if !matches!(key, fav_core::pyjson::Key::Str(name) if name == "skins") {
            ship.insert(key.clone(), value.clone());
        }
    }
    if !class_name.is_empty() && !ship.contains_key("className") {
        ship.insert("className", Value::Str(class_name.to_owned()));
    }
    ship.insert("skins", Value::List(skins.into_iter().map(Value::Dict).collect()));
    let mut payload = Dict::new();
    payload.insert("locale", Value::Str(region.to_owned()));
    payload.insert("catalogRevision", Value::Str(revision.to_owned()));
    payload.insert("ship", Value::Dict(ship));
    payload
}

/// The ship's resource name for its directory: the painting of its default skin (what the
/// older index called `resourceKey`), else empty, which keys the ship as `ship-<id>`.
fn api_resource_key(ship: &Dict, skins: &[&Dict]) -> String {
    let default_id = plain_int(ship.get("defaultSkinId"));
    skins
        .iter()
        .find(|skin| plain_int(skin.get("id")) == default_id)
        .or_else(|| skins.first())
        .map(|skin| optional_str(skin, "painting"))
        .unwrap_or_default()
}

/// The ship index the parsers read, built from the catalog index and the merged details
/// (by ship id). A ship without a detail keeps only its index entry, so it lists no model.
pub fn l2d_su_api_index_payload<S: BuildHasher>(index: &L2DSuApiIndex, details: &HashMap<i128, Dict, S>) -> Dict {
    let mut ships = Vec::with_capacity(index.ships.len());
    for index_ship in &index.ships {
        let ship_id = api_ship_id(index_ship);
        let detail_ship = details.get(&ship_id).and_then(|detail| detail.get("ship")).and_then(Value::as_dict);
        let skins: Vec<&Dict> = match detail_ship.and_then(|ship| ship.get("skins")) {
            Some(Value::List(skins)) => skins.iter().filter_map(Value::as_dict).collect(),
            _ => Vec::new(),
        };
        let mut ship = Dict::new();
        for (key, value) in index_ship.iter() {
            if !matches!(key, fav_core::pyjson::Key::Str(name) if name == "skins") {
                ship.insert(key.clone(), value.clone());
            }
        }
        ship.insert("resourceKey", Value::Str(api_resource_key(index_ship, &skins)));
        ship.insert("skins", Value::List(skins.into_iter().cloned().map(Value::Dict).collect()));
        ships.push(Value::Dict(ship));
    }
    let mut payload = Dict::new();
    for field in ["locale", "version", "generatedAt"] {
        if let Some(value) = index.payload.get(field) {
            payload.insert(field, value.clone());
        }
    }
    payload.insert("ships", Value::List(ships));
    payload
}

/// Copy the English ship and skin names of `english` (the EN catalog index) onto `data`.
pub fn apply_l2d_su_api_english_names(data: &mut L2DSuIndexData, english: &L2DSuApiIndex) {
    let mut ship_names: HashMap<i128, String> = HashMap::new();
    let mut skin_names: HashMap<i128, String> = HashMap::new();
    for ship in &english.ships {
        let name = optional_str(ship, "name");
        if !name.is_empty() {
            ship_names.insert(api_ship_id(ship), name);
        }
        if let Some(Value::List(skins)) = ship.get("skins") {
            for skin in skins.iter().filter_map(Value::as_dict) {
                let (Some(id), name) = (plain_int(skin.get("id")), optional_str(skin, "name")) else {
                    continue;
                };
                if !name.is_empty() {
                    skin_names.insert(id, name);
                }
            }
        }
    }
    for character in &mut data.characters {
        if let Some(name) = ship_names.get(&character.char_id) {
            character.char_name_en.clone_from(name);
        }
        for model in character
            .live2d
            .iter_mut()
            .chain(character.spine.iter_mut())
            .chain(character.paintings.iter_mut())
        {
            model.costume_name_en = skin_names.get(&model.costume_id).cloned().unwrap_or_default();
        }
    }
}

/// The l2d.su snapshot from the catalog API: the index built from the merged details, with
/// the English names. `errors` are the requests that failed on the way.
pub fn build_l2d_su_api_snapshot<S: BuildHasher>(
    metadata: SourceFetchMetadata,
    region: &str,
    index: &L2DSuApiIndex,
    english: Option<&L2DSuApiIndex>,
    details: &HashMap<i128, Dict, S>,
    errors: Vec<SourceSnapshotError>,
) -> Result<L2DSuSourceSnapshot, PyError> {
    let payload = l2d_su_api_index_payload(index, details);
    let text = fav_core::pyjson::dumps(&Value::Dict(payload), &DumpOptions::plain())
        .map_err(|error| PyError::new("TypeError", error.to_string()))?;
    let mut parsed = parse_l2d_su_ship_index(&text, region)?;
    if let Some(english) = english {
        apply_l2d_su_api_english_names(&mut parsed, english);
    }
    Ok(L2DSuSourceSnapshot {
        metadata,
        region: parsed.region,
        game_version: parsed.game_version,
        generated_at: parsed.generated_at,
        ship_count: parsed.ship_count,
        characters: parsed.characters,
        new_skins: parsed.new_skins,
        filters: parsed.filters,
        skin_update_history: parsed.skin_update_history,
        errors,
        source: "l2d.su",
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::*;
    use crate::azurlane::l2d_sources::{
        AzurLaneSourceSnapshots, ModelKind, NagamiSourceSnapshot, build_azurlane_model_catalog, l2d_su_api_skin_url, l2d_su_voice_url,
        parse_l2d_su_ship_voices,
    };

    const PAINTING: &str = "azurlane/assets/6d6f3df40aeea37b/64c8e1fbef08cd4f20cd5f5e7ecd31c0.json#azp2=aa.bb";
    const MODEL: &str = "azurlane/assets/46502b5d07547dc0/85006508698d66819d58ad126b4365f2.model3.json#azp2=cc.dd";
    const VOICE: &str = "azurlane/assets/30050226b0b687d0/4e31c3539d76d5f74cfeed6ae27ef95c.ogg";

    /// An index entry as `/api/catalogs/azurlane/<region>` lists it (2026-12-17).
    fn index_ship(name: &str, skin_name: &str) -> serde_json::Value {
        json!({
            "shipGroupId": 10117,
            "name": name,
            "englishName": "USS Laffey",
            "defaultSkinId": 101_170,
            "typeId": 1,
            "assetPaths": {"squareIcon": "azurlane/assets/8efa87c83532d693/97ca1a820a87900744cfaba81bfa0b00.webp"},
            "skins": [{"id": 101_170, "name": skin_name, "skinType": -1, "shopTypeName": "", "modelType": "live2d"}],
        })
    }

    fn index(name: &str, skin_name: &str) -> L2DSuApiIndex {
        let payload = json!({
            "locale": "CN",
            "version": "9.8.166",
            "catalogRevision": "rev 1",
            "assetBaseUrl": "https://static.l2d.online/",
            "ships": [index_ship(name, skin_name)],
        });
        parse_l2d_su_api_index(&payload.to_string()).expect("index")
    }

    /// A skin detail as `/skins/<id>?revision=...` returns it, trimmed.
    fn skin_detail() -> String {
        json!({
            "locale": "CN",
            "catalogRevision": "rev 1",
            "ship": {
                "shipGroupId": 10117,
                "name": "拉菲",
                "skins": [{
                    "id": 101_170,
                    "painting": "lafei",
                    "prefab": "lafei",
                    "modelType": "live2d",
                    "skinType": -1,
                    "name": "拉菲",
                    "shopTypeName": "",
                    "paintingFaceIds": [],
                    "directResources": true,
                    "assetPaths": {
                        "paintingPaths": [PAINTING],
                        "squareIcon": "azurlane/assets/8efa87c83532d693/97ca1a820a87900744cfaba81bfa0b00.webp",
                        "shipyardIcon": "azurlane/assets/4aa2f63dae142ba8/5e57c42d04a863a58aa3e68c5fdf9747.webp",
                    },
                    "model": {"type": "live2d", "path": MODEL, "key": "lafei", "charId": 10117, "costumeId": 101_170},
                    "words": [{"key": "battle", "voiceName": "旗舰开战", "resourceKey": "warcry", "voicePath": VOICE, "text": "……"}],
                }],
            },
            "assetBaseUrl": "https://static.l2d.online/",
        })
        .to_string()
    }

    #[test]
    fn skin_urls_carry_the_revision() {
        assert_eq!(
            l2d_su_api_skin_url("CN", 101_170, "rev 1"),
            "https://api.l2d.su/api/catalogs/azurlane/CN/skins/101170?revision=rev%201"
        );
        assert_eq!(index("拉菲", "拉菲").revision(), "rev 1");
    }

    #[test]
    fn the_fingerprint_follows_the_index_entry() {
        let first = index("拉菲", "拉菲");
        let renamed = index("拉菲", "新皮肤");
        let fingerprint = api_ship_fingerprint(&first.ships[0]);
        assert!(fingerprint.starts_with(API_DETAIL_FINGERPRINT_PREFIX));
        assert_eq!(fingerprint, api_ship_fingerprint(&index("拉菲", "拉菲").ships[0]));
        assert_ne!(fingerprint, api_ship_fingerprint(&renamed.ships[0]));
    }

    #[test]
    fn a_skin_detail_must_describe_the_skin_asked_for() {
        let (_ship, skin) = parse_l2d_su_api_skin(&skin_detail(), 101_170).expect("skin");
        assert_eq!(optional_str(&skin, "painting"), "lafei");
        assert!(parse_l2d_su_api_skin(&skin_detail(), 101_171).is_err());
    }

    #[test]
    fn merged_details_build_the_catalog() {
        let cn = index("拉菲", "拉菲");
        let en = index("Laffey", "Laffey");
        let (_ship, skin) = parse_l2d_su_api_skin(&skin_detail(), 101_170).expect("skin");
        let detail = merge_l2d_su_api_ship_detail(&cn.ships[0], vec![skin], &cn.revision(), "CN", "Benson");
        let ship = detail.get("ship").and_then(Value::as_dict).expect("ship");
        assert_eq!(optional_str(ship, "className"), "Benson");
        assert_eq!(api_ship_skin_ids(&cn.ships[0]), vec![101_170]);

        let details = HashMap::from([(10117, detail.clone())]);
        let snapshot = build_l2d_su_api_snapshot(
            SourceFetchMetadata::for_url("u", String::new()),
            "CN",
            &cn,
            Some(&en),
            &details,
            Vec::new(),
        )
        .expect("snapshot");
        assert_eq!(snapshot.game_version, "9.8.166");
        let character = &snapshot.characters[0];
        assert_eq!(character.char_key, "lafei");
        assert_eq!(character.char_name_en, "Laffey");

        let snapshots = AzurLaneSourceSnapshots {
            l2d_su: snapshot,
            nagami: NagamiSourceSnapshot::new(SourceFetchMetadata::for_url("n", String::new())),
        };
        let catalog = build_azurlane_model_catalog(&snapshots).expect("catalog");
        let live2d = catalog
            .entries
            .iter()
            .find(|entry| entry.r#type == ModelKind::Live2d)
            .expect("live2d entry");
        assert_eq!(live2d.character.key, "lafei");
        assert_eq!(live2d.costume.id, Some(101_170));
        assert_eq!(live2d.resources.primary_url, format!("https://static.l2d.online/{MODEL}"));
        let painting = catalog
            .entries
            .iter()
            .find(|entry| entry.r#type == ModelKind::Painting)
            .expect("painting entry");
        assert_eq!(
            painting.resources.painting_index_url,
            format!("https://static.l2d.online/{PAINTING}")
        );

        let payload = fav_core::pyjson::dumps(&Value::Dict(detail), &DumpOptions::plain()).expect("dump");
        let voices = parse_l2d_su_ship_voices(&payload).expect("voices");
        let (costume, lines) = &voices[0];
        assert_eq!(*costume, 101_170);
        assert_eq!(l2d_su_voice_url(&lines[0].voice_path), format!("https://static.l2d.online/{VOICE}"));
    }

    #[test]
    fn a_ship_without_a_detail_keys_by_its_id() {
        let cn = index("拉菲", "拉菲");
        let payload = l2d_su_api_index_payload(&cn, &HashMap::new());
        let text = fav_core::pyjson::dumps(&Value::Dict(payload), &DumpOptions::plain()).expect("dump");
        let parsed = parse_l2d_su_ship_index(&text, "CN").expect("index");
        assert_eq!(parsed.characters[0].char_key, "ship-10117");
    }
}
