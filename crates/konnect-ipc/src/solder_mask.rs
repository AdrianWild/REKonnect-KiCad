//! Tracks, arcs and copper graphics with a solder-mask opening over them
//! (`solder_mask.expose_copper`, KiCad 10.0.7 and later).
//!
//! Each create is answered from a second read of the board, never from the
//! reply to the create: that reply is the item as sent, and KiCad drops an
//! opening it does not apply (a margin with no exposure, an opening on a
//! layer that has no mask).

use super::{arcs_from_items, tracks_from_items, KiCadIpcClient};
use crate::gen::kiapi;
use crate::item_options::{IpcSolderMask, SolderMaskOpening};
use crate::types::{IpcTrack, IpcTrackArc};
use anyhow::Result;
use kiapi::common::types::KiCadObjectType;
use prost::Message;
use std::collections::HashMap;

const TRACK: &str = "kiapi.board.types.Track";
const ARC: &str = "kiapi.board.types.Arc";
const SHAPE: &str = "kiapi.board.types.BoardGraphicShape";

/// The id and solder-mask opening of a track, an arc or a graphic shape;
/// `None` for any other item.
fn opening_of(item: &prost_types::Any) -> Option<(String, Option<IpcSolderMask>)> {
    use kiapi::board::types as board;
    let bytes = item.value.as_slice();
    let (id, overrides) = match crate::builders::any_type_name(item) {
        TRACK => {
            let track = board::Track::decode(bytes).ok()?;
            (track.id, track.solder_mask)
        }
        ARC => {
            let arc = board::Arc::decode(bytes).ok()?;
            (arc.id, arc.solder_mask)
        }
        SHAPE => {
            let shape = board::BoardGraphicShape::decode(bytes).ok()?;
            (shape.id, shape.solder_mask)
        }
        _ => return None,
    };
    Some((id?.value, IpcSolderMask::from_overrides(overrides.as_ref())))
}

impl KiCadIpcClient {
    /// Straight tracks with the solder-mask opening of each, from one read.
    pub fn get_tracks_with_solder_mask_in(
        &self,
        document: kiapi::common::types::DocumentSpecifier,
        net_filter: Option<&str>,
        layer_filter: Option<&str>,
    ) -> Result<Vec<(IpcTrack, Option<IpcSolderMask>)>> {
        let items = self.get_items_in(document, KiCadObjectType::KotPcbTrace)?;
        Ok(items
            .iter()
            .filter_map(|item| {
                let track = tracks_from_items(std::slice::from_ref(item), net_filter, layer_filter)
                    .pop()?;
                let opening = opening_of(item).and_then(|(_, opening)| opening);
                Some((track, opening))
            })
            .collect())
    }

    /// The solder-mask openings on the board, by item id, among items of the
    /// given kinds (tracks, arcs, graphic shapes). An item with no opening is
    /// not in the map.
    pub fn get_solder_mask_openings_in(
        &self,
        document: kiapi::common::types::DocumentSpecifier,
        kinds: &[KiCadObjectType],
    ) -> Result<HashMap<String, IpcSolderMask>> {
        let items = self.get_items_of_types_in(document, kinds)?;
        Ok(items
            .iter()
            .filter_map(opening_of)
            .filter_map(|(id, opening)| Some((id, opening?)))
            .collect())
    }

    /// As [`Self::add_track_path_in`], with a solder-mask opening over every
    /// segment. Each segment comes back with the opening the board holds for
    /// it afterwards.
    pub fn add_track_path_exposed_in(
        &self,
        document: kiapi::common::types::DocumentSpecifier,
        net_name: &str,
        layer: &str,
        width_mm: f64,
        points: &[(f64, f64)],
        opening: SolderMaskOpening,
    ) -> Result<Vec<(IpcTrack, Option<IpcSolderMask>)>> {
        let net_code = self.resolve_net_code_in(document.clone(), net_name)?;
        let items = points
            .windows(2)
            .map(|pair| {
                let mut track = crate::builders::build_track(
                    net_name, net_code, layer, width_mm, pair[0].0, pair[0].1, pair[1].0, pair[1].1,
                );
                track.solder_mask = Some(opening.to_overrides());
                crate::builders::pack_any(&track, TRACK)
            })
            .collect();
        let created = self.create_items_in_returning(document.clone(), items)?;
        let order: Vec<String> = tracks_from_items(&created, None, None)
            .into_iter()
            .map(|track| track.uuid)
            .collect();
        let mut live: HashMap<String, (IpcTrack, Option<IpcSolderMask>)> = self
            .get_tracks_with_solder_mask_in(document, None, None)?
            .into_iter()
            .map(|entry| (entry.0.uuid.clone(), entry))
            .collect();
        Ok(order.iter().filter_map(|uuid| live.remove(uuid)).collect())
    }

    /// As [`Self::add_track_arc_in`], with a solder-mask opening over the arc.
    #[allow(clippy::too_many_arguments)]
    pub fn add_track_arc_exposed_in(
        &self,
        document: kiapi::common::types::DocumentSpecifier,
        net_name: &str,
        layer: &str,
        width_mm: f64,
        start: (f64, f64),
        mid: (f64, f64),
        end: (f64, f64),
        opening: SolderMaskOpening,
    ) -> Result<Option<(IpcTrackArc, Option<IpcSolderMask>)>> {
        let net_code = self.resolve_net_code_in(document.clone(), net_name)?;
        let mut arc = crate::builders::build_track_arc(
            net_name, net_code, layer, width_mm, start.0, start.1, mid.0, mid.1, end.0, end.1,
        );
        arc.solder_mask = Some(opening.to_overrides());
        let created = self.create_items_in_returning(
            document.clone(),
            vec![crate::builders::pack_any(&arc, ARC)],
        )?;
        let Some(uuid) = arcs_from_items(&created, None, None)
            .into_iter()
            .next()
            .map(|arc| arc.uuid)
        else {
            return Ok(None);
        };
        let items = self.get_items_in(document, KiCadObjectType::KotPcbArc)?;
        Ok(items.iter().find_map(|item| {
            let arc = arcs_from_items(std::slice::from_ref(item), None, None).pop()?;
            (arc.uuid == uuid).then(|| {
                let opening = opening_of(item).and_then(|(_, opening)| opening);
                (arc, opening)
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiapi::board::types as board;

    fn kiid(value: &str) -> Option<kiapi::common::types::Kiid> {
        Some(kiapi::common::types::Kiid {
            value: value.to_string(),
        })
    }

    #[test]
    fn an_opening_is_read_from_each_kind_that_can_carry_one() {
        let opening = SolderMaskOpening {
            margin_mm: Some(0.1),
        };
        let mut track = crate::builders::build_track("N", 1, "F.Cu", 0.5, 0.0, 0.0, 1.0, 0.0);
        track.id = kiid("track");
        track.solder_mask = Some(opening.to_overrides());
        let mut arc =
            crate::builders::build_track_arc("N", 1, "F.Cu", 0.5, 0.0, 0.0, 1.0, 1.0, 2.0, 0.0);
        arc.id = kiid("arc");
        let mut shape = crate::builders::board_rectangle("F.Cu", 0.1, 0.0, 0.0, 1.0, 1.0, true);
        shape.id = kiid("shape");
        shape.solder_mask = Some(SolderMaskOpening::default().to_overrides());

        let read = |any: prost_types::Any| opening_of(&any).unwrap();
        let (id, mask) = read(crate::builders::pack_any(&track, TRACK));
        assert_eq!(id, "track");
        assert_eq!(mask.unwrap().margin_mm, Some(0.1));
        let (id, mask) = read(crate::builders::pack_any(&arc, ARC));
        assert_eq!((id.as_str(), mask), ("arc", None));
        let (id, mask) = read(crate::builders::pack_any(&shape, SHAPE));
        assert_eq!(id, "shape");
        assert_eq!(
            mask,
            Some(IpcSolderMask {
                expose_copper: true,
                margin_mm: None
            })
        );

        let via = crate::builders::build_via("N", 1, 0.0, 0.0, 0.3, 0.6);
        assert!(
            opening_of(&crate::builders::pack_any(&via, "kiapi.board.types.Via")).is_none(),
            "a via's type is not one that carries a track opening"
        );
        let _ = board::Track::default();
    }
}
