//! Editor-view, document and query commands of KiCad's IPC API that came into
//! use with KiCad 10.0.9: the active and visible layers, the board editor's
//! appearance settings, saving a copy of a live document, and the item
//! queries KiCad answers itself (by net, by net class, by copper connection,
//! by id, hit test, padstack presence).
//!
//! Each method sends one command and returns KiCad's answer. A command an
//! older KiCad does not know comes back as an [`ApiStatusError`] whose
//! `is_unsupported()` is true; callers decide what that means for them.

use super::{
    arcs_from_items, ensure_item_request_ok, footprint_reference, header_for, kiid_value,
    layer_enum_to_name, nm_to_mm, pad_type_name, tracks_from_items, unpack_any, unpack_required,
    vias_from_items, zones_from_items, ApiStatusError, KiCadIpcClient,
};
use crate::gen::kiapi;
use crate::types::{IpcTrack, IpcTrackArc, IpcVia, IpcZone};
use anyhow::{Context, Result};
use kiapi::board::commands as board_commands;
use kiapi::board::types::BoardLayer;
use kiapi::common::commands as common_commands;
use kiapi::common::types::{DocumentSpecifier, KiCadObjectType, Kiid};

/// What KiCad said about one pad or via on one layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PadstackPresenceOnLayer {
    /// The pad's or via's id.
    pub item: String,
    /// The layer, as KiCad's `BoardLayer` number.
    pub layer: i32,
    /// True when the padstack has a shape on the layer, false when it has
    /// none, `None` when KiCad answered "unknown".
    pub present: Option<bool>,
}

/// The selection as KiCad would put it on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSelection {
    /// Ids of the selected items.
    pub ids: Vec<String>,
    /// The items in KiCad's file format.
    pub contents: String,
}

/// The board's default line and text sizes for one class of layers, as Board
/// Setup > Text & Graphics > Defaults shows them.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct IpcGraphicsDefault {
    /// `silkscreen`, `copper`, `edges`, `courtyard`, `fabrication` or `other`.
    pub layer_class: &'static str,
    pub line_width_mm: Option<f64>,
    pub text_width_mm: Option<f64>,
    pub text_height_mm: Option<f64>,
    pub text_thickness_mm: Option<f64>,
}

/// A pad as an item query returns it, in absolute board coordinates.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct IpcQueriedPad {
    pub uuid: String,
    /// Id of the footprint the pad belongs to; empty when KiCad names none.
    pub footprint_uuid: String,
    /// That footprint's reference, filled in by
    /// [`KiCadIpcClient::name_pad_footprints_in`].
    pub footprint_reference: Option<String>,
    pub number: String,
    pub net_name: String,
    pub x: f64,
    pub y: f64,
    /// `smd`, `through_hole`, ... as KiCad classifies the pad.
    pub pad_type: Option<String>,
    pub layers: Vec<String>,
}

/// The answer of an item query, sorted by kind.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IpcCopperItems {
    pub tracks: Vec<IpcTrack>,
    pub arcs: Vec<IpcTrackArc>,
    pub vias: Vec<IpcVia>,
    pub pads: Vec<IpcQueriedPad>,
    pub zones: Vec<IpcZone>,
    /// How many items of each other kind KiCad returned, by message name.
    pub other_kinds: std::collections::BTreeMap<String, usize>,
}

impl IpcCopperItems {
    /// Sort KiCad's mixed item list into tracks, arcs, vias, pads and zones.
    pub fn from_items(items: &[prost_types::Any]) -> Result<Self> {
        use prost::Message;
        let mut sorted = IpcCopperItems {
            tracks: tracks_from_items(items, None, None),
            arcs: arcs_from_items(items, None, None),
            vias: vias_from_items(items, None),
            zones: zones_from_items(items),
            ..Default::default()
        };
        for item in items {
            let kind = crate::builders::any_type_name(item);
            match kind {
                "kiapi.board.types.Track"
                | "kiapi.board.types.Arc"
                | "kiapi.board.types.Via"
                | "kiapi.board.types.Zone" => {}
                "kiapi.board.types.Pad" => {
                    let pad = kiapi::board::types::Pad::decode(item.value.as_slice())
                        .context("KiCad returned an unreadable pad")?;
                    let position = pad.position.unwrap_or_default();
                    sorted.pads.push(IpcQueriedPad {
                        uuid: kiid_value(pad.id),
                        footprint_uuid: kiid_value(pad.parent),
                        footprint_reference: None,
                        number: pad.number,
                        net_name: pad.net.map(|net| net.name).unwrap_or_default(),
                        x: nm_to_mm(position.x_nm),
                        y: nm_to_mm(position.y_nm),
                        pad_type: pad_type_name(pad.r#type),
                        layers: pad
                            .pad_stack
                            .map(|stack| {
                                stack
                                    .layers
                                    .iter()
                                    .map(|layer| layer_enum_to_name(*layer).to_string())
                                    .collect()
                            })
                            .unwrap_or_default(),
                    });
                }
                other => {
                    let name = other.rsplit('.').next().unwrap_or(other).to_string();
                    *sorted.other_kinds.entry(name).or_default() += 1;
                }
            }
        }
        Ok(sorted)
    }

    /// The ids of every sorted item, tracks first.
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        ids.extend(self.tracks.iter().map(|item| item.uuid.clone()));
        ids.extend(self.arcs.iter().map(|item| item.uuid.clone()));
        ids.extend(self.vias.iter().map(|item| item.uuid.clone()));
        ids.extend(self.pads.iter().map(|item| item.uuid.clone()));
        ids.extend(self.zones.iter().map(|item| item.uuid.clone()));
        ids
    }

    /// Keep only the items whose id is in `keep`.
    pub fn retain_ids(&mut self, keep: &std::collections::BTreeSet<String>) {
        self.tracks.retain(|item| keep.contains(&item.uuid));
        self.arcs.retain(|item| keep.contains(&item.uuid));
        self.vias.retain(|item| keep.contains(&item.uuid));
        self.pads.retain(|item| keep.contains(&item.uuid));
        self.zones.retain(|item| keep.contains(&item.uuid));
    }
}

fn kiids(ids: &[String]) -> Vec<Kiid> {
    ids.iter().map(|id| Kiid { value: id.clone() }).collect()
}

fn type_numbers(types: &[KiCadObjectType]) -> Vec<i32> {
    types.iter().map(|kind| *kind as i32).collect()
}

impl KiCadIpcClient {
    /// The layer the board editor draws on now, as KiCad's `BoardLayer` number.
    pub fn get_active_layer_in(&self, document: DocumentSpecifier) -> Result<i32> {
        let command = board_commands::GetActiveLayer {
            board: Some(document),
        };
        let response: board_commands::BoardLayerResponse = unpack_required(
            self.send_command(&command, "kiapi.board.commands.GetActiveLayer")?,
            "GetActiveLayer",
        )?;
        Ok(response.layer)
    }

    /// Make `layer` the layer the board editor draws on. KiCad's reply carries
    /// nothing; read the layer back with [`Self::get_active_layer_in`].
    pub fn set_active_layer_in(
        &self,
        document: DocumentSpecifier,
        layer: BoardLayer,
    ) -> Result<()> {
        let command = board_commands::SetActiveLayer {
            board: Some(document),
            layer: layer as i32,
        };
        self.send_command(&command, "kiapi.board.commands.SetActiveLayer")?;
        Ok(())
    }

    /// The layers the board editor shows now, as `BoardLayer` numbers.
    pub fn get_visible_layers_in(&self, document: DocumentSpecifier) -> Result<Vec<i32>> {
        let command = board_commands::GetVisibleLayers {
            board: Some(document),
        };
        let response: board_commands::BoardLayers = unpack_required(
            self.send_command(&command, "kiapi.board.commands.GetVisibleLayers")?,
            "GetVisibleLayers",
        )?;
        Ok(response.layers)
    }

    /// Show exactly `layers` in the board editor and hide every other layer.
    pub fn set_visible_layers_in(
        &self,
        document: DocumentSpecifier,
        layers: &[BoardLayer],
    ) -> Result<()> {
        let command = board_commands::SetVisibleLayers {
            board: Some(document),
            layers: layers.iter().map(|layer| *layer as i32).collect(),
        };
        self.send_command(&command, "kiapi.board.commands.SetVisibleLayers")?;
        Ok(())
    }

    /// How the board editor draws inactive layers, net colours, the ratsnest
    /// and whether the view is flipped. This belongs to the editor window, not
    /// to a board, so the command names no document.
    pub fn get_board_editor_appearance(
        &self,
    ) -> Result<board_commands::BoardEditorAppearanceSettings> {
        let command = board_commands::GetBoardEditorAppearanceSettings {};
        unpack_required(
            self.send_command(
                &command,
                "kiapi.board.commands.GetBoardEditorAppearanceSettings",
            )?,
            "GetBoardEditorAppearanceSettings",
        )
    }

    /// Replace the board editor's appearance settings. Every field is sent, so
    /// start from [`Self::get_board_editor_appearance`] to keep the others.
    pub fn set_board_editor_appearance(
        &self,
        settings: board_commands::BoardEditorAppearanceSettings,
    ) -> Result<()> {
        let command = board_commands::SetBoardEditorAppearanceSettings {
            settings: Some(settings),
        };
        self.send_command(
            &command,
            "kiapi.board.commands.SetBoardEditorAppearanceSettings",
        )?;
        Ok(())
    }

    /// Write the document as it is in the editor now, unsaved changes
    /// included, to `path`. The editor keeps its own document and file.
    pub fn save_copy_of_document_in(
        &self,
        document: DocumentSpecifier,
        path: &str,
        overwrite: bool,
        include_project: bool,
    ) -> Result<()> {
        let command = common_commands::SaveCopyOfDocument {
            document: Some(document),
            path: path.to_string(),
            options: Some(common_commands::SaveOptions {
                overwrite,
                include_project,
            }),
        };
        self.send_command(&command, "kiapi.common.commands.SaveCopyOfDocument")?;
        Ok(())
    }

    /// Throw away the editor's unsaved changes and load the document from its
    /// file again.
    pub fn revert_document_in(&self, document: DocumentSpecifier) -> Result<()> {
        let command = common_commands::RevertDocument {
            document: Some(document),
        };
        self.send_command(&command, "kiapi.common.commands.RevertDocument")?;
        Ok(())
    }

    /// The current selection in KiCad's file format, as Copy would produce it.
    pub fn save_selection_to_string(&self) -> Result<SavedSelection> {
        let command = common_commands::SaveSelectionToString {};
        let response: common_commands::SavedSelectionResponse = unpack_required(
            self.send_command(&command, "kiapi.common.commands.SaveSelectionToString")?,
            "SaveSelectionToString",
        )?;
        Ok(SavedSelection {
            ids: response.ids.into_iter().map(|id| id.value).collect(),
            contents: response.contents,
        })
    }

    /// Whether the point (in nanometres) lies on the item, within `tolerance_nm`.
    /// `None` when KiCad answers "unknown".
    pub fn hit_test_in(
        &self,
        document: DocumentSpecifier,
        item_id: &str,
        x_nm: i64,
        y_nm: i64,
        tolerance_nm: i32,
    ) -> Result<Option<bool>> {
        let command = common_commands::HitTest {
            header: Some(header_for(document)),
            id: Some(Kiid {
                value: item_id.to_string(),
            }),
            position: Some(kiapi::common::types::Vector2 { x_nm, y_nm }),
            tolerance: tolerance_nm,
        };
        let response: common_commands::HitTestResponse = unpack_required(
            self.send_command(&command, "kiapi.common.commands.HitTest")?,
            "HitTest",
        )?;
        Ok(match response.result() {
            common_commands::HitTestResult::HtrHit => Some(true),
            common_commands::HitTestResult::HtrNoHit => Some(false),
            common_commands::HitTestResult::HtrUnknown => None,
        })
    }

    /// The items with these ids. An id KiCad does not find is left out of the
    /// answer, so compare the count when every id must exist.
    pub fn get_items_by_id_in(
        &self,
        document: DocumentSpecifier,
        ids: &[String],
    ) -> Result<Vec<prost_types::Any>> {
        let command = common_commands::GetItemsById {
            header: Some(header_for(document)),
            items: kiids(ids),
        };
        self.items_response(
            self.send_command(&command, "kiapi.common.commands.GetItemsById")?,
            "GetItemsById",
        )
    }

    /// The copper items (pads, vias, tracks, zones) on the named nets. With
    /// `types` empty KiCad returns all four kinds.
    pub fn get_items_by_net_in(
        &self,
        document: DocumentSpecifier,
        net_names: &[String],
        types: &[KiCadObjectType],
    ) -> Result<Vec<prost_types::Any>> {
        let command = board_commands::GetItemsByNet {
            header: Some(header_for(document)),
            types: type_numbers(types),
            nets: net_names
                .iter()
                .map(|name| kiapi::board::types::Net {
                    name: name.clone(),
                    ..Default::default()
                })
                .collect(),
        };
        self.items_response(
            self.send_command(&command, "kiapi.board.commands.GetItemsByNet")?,
            "GetItemsByNet",
        )
    }

    /// The copper items whose net is in one of the named net classes.
    pub fn get_items_by_net_class_in(
        &self,
        document: DocumentSpecifier,
        net_classes: &[String],
        types: &[KiCadObjectType],
    ) -> Result<Vec<prost_types::Any>> {
        let command = board_commands::GetItemsByNetClass {
            header: Some(header_for(document)),
            types: type_numbers(types),
            net_classes: net_classes.to_vec(),
        };
        self.items_response(
            self.send_command(&command, "kiapi.board.commands.GetItemsByNetClass")?,
            "GetItemsByNetClass",
        )
    }

    /// The items joined by copper to any of the source items, as KiCad's own
    /// connectivity sees it. With `types` empty every kind is returned.
    pub fn get_connected_items_in(
        &self,
        document: DocumentSpecifier,
        source_ids: &[String],
        types: &[KiCadObjectType],
    ) -> Result<Vec<prost_types::Any>> {
        let command = board_commands::GetConnectedItems {
            header: Some(header_for(document)),
            items: kiids(source_ids),
            types: type_numbers(types),
        };
        self.items_response(
            self.send_command(&command, "kiapi.board.commands.GetConnectedItems")?,
            "GetConnectedItems",
        )
    }

    /// The items of one kind, narrowed to one net when `net` is given.
    ///
    /// With a net, KiCad does the narrowing (`GetItemsByNet`) so a query for
    /// one net of a large board does not transfer every track. A KiCad that
    /// does not answer that command is asked for all items of the kind
    /// instead; the caller filters by net either way.
    pub(super) fn items_of_kind_on_net_in(
        &self,
        document: DocumentSpecifier,
        kind: KiCadObjectType,
        net: Option<&str>,
    ) -> Result<Vec<prost_types::Any>> {
        let Some(net) = net.filter(|name| !name.is_empty()) else {
            return self.get_items_in(document, kind);
        };
        match self.get_items_by_net_in(document.clone(), &[net.to_string()], &[kind]) {
            Ok(items) => Ok(items),
            // Unreachable is the one failure asking again cannot cure. Any
            // other one (a refusal, or an answer without a body) may only
            // mean this KiCad does not serve the narrowed query.
            Err(error) if crate::is_transport_unreachable(&error) => Err(error),
            Err(_) => self.get_items_in(document, kind),
        }
    }

    /// Fill in the reference of the footprint each pad belongs to.
    pub fn name_pad_footprints_in(
        &self,
        document: DocumentSpecifier,
        pads: &mut [IpcQueriedPad],
    ) -> Result<()> {
        use prost::Message;
        if pads.is_empty() {
            return Ok(());
        }
        let mut references = std::collections::BTreeMap::new();
        for item in &self.get_items_in(document, KiCadObjectType::KotPcbFootprint)? {
            if !crate::builders::any_is(item, "kiapi.board.types.FootprintInstance") {
                continue;
            }
            let footprint = kiapi::board::types::FootprintInstance::decode(item.value.as_slice())
                .context("KiCad returned an unreadable footprint instance")?;
            references.insert(
                kiid_value(footprint.id.clone()),
                footprint_reference(&footprint).to_string(),
            );
        }
        for pad in pads {
            pad.footprint_reference = references.get(&pad.footprint_uuid).cloned();
        }
        Ok(())
    }

    fn items_response(
        &self,
        response: Option<prost_types::Any>,
        command_name: &str,
    ) -> Result<Vec<prost_types::Any>> {
        let response: common_commands::GetItemsResponse = unpack_required(response, command_name)?;
        ensure_item_request_ok(response.status, command_name)?;
        Ok(response.items)
    }

    /// The project's net classes as KiCad holds them now.
    pub fn get_net_classes(&self) -> Result<Vec<kiapi::common::project::NetClass>> {
        let command = common_commands::GetNetClasses {};
        let response: common_commands::NetClassesResponse = unpack_required(
            self.send_command(&command, "kiapi.common.commands.GetNetClasses")?,
            "GetNetClasses",
        )?;
        Ok(response.net_classes)
    }

    /// Add or replace net classes in the open project. With `replace_all`
    /// false the named classes are added or overwritten and every other class
    /// is kept; with it true the classes not named are removed (KiCad always
    /// keeps "Default"). Read the result back with [`Self::get_net_classes`].
    pub fn set_net_classes(
        &self,
        net_classes: Vec<kiapi::common::project::NetClass>,
        replace_all: bool,
    ) -> Result<()> {
        let merge_mode = if replace_all {
            kiapi::common::types::MapMergeMode::MmmReplace
        } else {
            kiapi::common::types::MapMergeMode::MmmMerge
        };
        let command = common_commands::SetNetClasses {
            net_classes,
            merge_mode: merge_mode as i32,
        };
        self.send_command(&command, "kiapi.common.commands.SetNetClasses")?;
        Ok(())
    }

    /// The board's default text size and line thickness per layer class.
    pub fn get_graphics_defaults_in(
        &self,
        document: DocumentSpecifier,
    ) -> Result<kiapi::board::GraphicsDefaults> {
        let command = board_commands::GetGraphicsDefaults {
            board: Some(document),
        };
        let response: board_commands::GraphicsDefaultsResponse = unpack_required(
            self.send_command(&command, "kiapi.board.commands.GetGraphicsDefaults")?,
            "GetGraphicsDefaults",
        )?;
        response
            .defaults
            .context("KiCad's GraphicsDefaultsResponse carries no defaults")
    }

    /// [`Self::get_graphics_defaults_in`] in millimetres, one entry per layer
    /// class KiCad names.
    pub fn graphics_defaults_in(
        &self,
        document: DocumentSpecifier,
    ) -> Result<Vec<IpcGraphicsDefault>> {
        use kiapi::board::BoardLayerClass;
        let defaults = self.get_graphics_defaults_in(document)?;
        Ok(defaults
            .layers
            .iter()
            .filter_map(|entry| {
                let layer_class = match entry.layer() {
                    BoardLayerClass::BlcSilkscreen => "silkscreen",
                    BoardLayerClass::BlcCopper => "copper",
                    BoardLayerClass::BlcEdges => "edges",
                    BoardLayerClass::BlcCourtyard => "courtyard",
                    BoardLayerClass::BlcFabrication => "fabrication",
                    BoardLayerClass::BlcOther => "other",
                    BoardLayerClass::BlcUnknown => return None,
                };
                let text = entry.text.as_ref();
                let size = text.and_then(|text| text.size.as_ref());
                Some(IpcGraphicsDefault {
                    layer_class,
                    line_width_mm: entry.line_thickness.as_ref().map(|d| nm_to_mm(d.value_nm)),
                    text_width_mm: size.map(|size| nm_to_mm(size.x_nm)),
                    text_height_mm: size.map(|size| nm_to_mm(size.y_nm)),
                    text_thickness_mm: text
                        .and_then(|text| text.stroke_width.as_ref())
                        .map(|d| nm_to_mm(d.value_nm)),
                })
            })
            .collect())
    }

    /// The layer a name stands for on this board: a standard name or the
    /// user's own name for a layer. Returns the `BoardLayer` number.
    pub fn get_board_layer_by_name_in(
        &self,
        document: DocumentSpecifier,
        name: &str,
    ) -> Result<i32> {
        let command = board_commands::GetBoardLayerByName {
            board: Some(document),
            name: name.to_string(),
        };
        let response: board_commands::BoardLayerResponse = unpack_required(
            self.send_command(&command, "kiapi.board.commands.GetBoardLayerByName")?,
            "GetBoardLayerByName",
        )?;
        Ok(response.layer)
    }

    /// The layer a name means on this board, or `None` when no layer has it.
    ///
    /// KiCad is asked first, because only it knows the names a user gave to
    /// layers. A KiCad without that command (before 10.0.6), or one that does
    /// not know the name, leaves the standard KiCad names.
    pub fn resolve_board_layer_in(
        &self,
        document: DocumentSpecifier,
        name: &str,
    ) -> Result<Option<BoardLayer>> {
        let known =
            |layer: BoardLayer| !matches!(layer, BoardLayer::BlUndefined | BoardLayer::BlUnknown);
        match self.get_board_layer_by_name_in(document, name) {
            Ok(number) => {
                if let Some(layer) = BoardLayer::try_from(number).ok().filter(|l| known(*l)) {
                    return Ok(Some(layer));
                }
            }
            Err(error) if ApiStatusError::from_error(&error).is_some() => {}
            Err(error) => return Err(error),
        }
        Ok(crate::builders::try_layer_from_name(name)
            .ok()
            .filter(|layer| known(*layer)))
    }

    /// Whether each pad or via has a shape on each of the layers. This asks
    /// KiCad because a padstack may drop its shape on unconnected layers.
    pub fn check_padstack_presence_in(
        &self,
        document: DocumentSpecifier,
        item_ids: &[String],
        layers: &[BoardLayer],
    ) -> Result<Vec<PadstackPresenceOnLayer>> {
        let command = board_commands::CheckPadstackPresenceOnLayers {
            board: Some(document),
            items: kiids(item_ids),
            layers: layers.iter().map(|layer| *layer as i32).collect(),
        };
        let Some(any) = self.send_command(
            &command,
            "kiapi.board.commands.CheckPadstackPresenceOnLayers",
        )?
        else {
            anyhow::bail!("KiCad returned no CheckPadstackPresenceOnLayers response payload");
        };
        let response: board_commands::PadstackPresenceResponse = unpack_any(&any)?;
        Ok(response
            .entries
            .into_iter()
            .map(|entry| PadstackPresenceOnLayer {
                present: match entry.presence() {
                    board_commands::PadstackPresence::PspPresent => Some(true),
                    board_commands::PadstackPresence::PspNotPresent => Some(false),
                    board_commands::PadstackPresence::PspUnknown => None,
                },
                item: entry.item.map(|id| id.value).unwrap_or_default(),
                layer: entry.layer,
            })
            .collect())
    }
}

/// Which pads and vias get teardrops switched on or off, and with what shape.
#[derive(Debug, Clone, PartialEq)]
pub struct TeardropRequest {
    /// True to switch teardrops on, false to switch them off.
    pub enable: bool,
    /// Whether vias are included.
    pub vias: bool,
    /// Whether pads are included.
    pub pads: bool,
    /// Only items on these nets; empty means every net.
    pub nets: Vec<String>,
    /// Preferred length as a fraction of the pad or via size.
    pub length_ratio: f64,
    /// Longest teardrop, in mm.
    pub max_length_mm: f64,
    /// Preferred width as a fraction of the pad or via size.
    pub width_ratio: f64,
    /// Widest teardrop, in mm.
    pub max_width_mm: f64,
    /// Curved edges instead of straight ones.
    pub curved: bool,
}

/// What a live teardrop change did, from KiCad's own answers after the commit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TeardropOutcome {
    /// Pads whose settings were changed.
    pub pads_changed: usize,
    /// Vias whose settings were changed.
    pub vias_changed: usize,
    /// Selected pads and vias that already had the requested settings.
    pub already_as_requested: usize,
    /// Teardrop zones on the board before the change.
    pub teardrop_zones_before: usize,
    /// Teardrop zones on the board after the change.
    pub teardrop_zones_after: usize,
    /// Ids of pads and vias that KiCad accepted but did not report back with
    /// the requested settings.
    pub not_applied: Vec<String>,
}

/// The answer to a live teardrop request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardropWrite {
    /// KiCad took the settings in one commit.
    Applied(TeardropOutcome),
    /// This KiCad's API carries no teardrop settings for pads and vias
    /// (older than 10.0.7), so nothing was sent.
    NotInThisKiCad,
}

impl TeardropRequest {
    fn selects_net(&self, net: Option<&kiapi::board::types::Net>) -> bool {
        let name = net.map(|net| net.name.as_str()).unwrap_or("");
        !name.is_empty() && (self.nets.is_empty() || self.nets.iter().any(|wanted| wanted == name))
    }

    /// The settings an item should end with, starting from the ones it has.
    /// Switching off changes only the mode, so the shape comes back unchanged
    /// if teardrops are switched on again in KiCad.
    fn applied_to(
        &self,
        current: &kiapi::board::types::PadTeardropSettings,
    ) -> kiapi::board::types::PadTeardropSettings {
        use kiapi::board::types::PadTeardropMode;
        let mut wanted = *current;
        if self.enable {
            wanted.mode = PadTeardropMode::PtmEnabled as i32;
            wanted.curved_edges = self.curved;
            wanted.best_length_ratio = self.length_ratio;
            wanted.best_width_ratio = self.width_ratio;
            wanted.max_length = Some(crate::builders::distance(self.max_length_mm));
            wanted.max_width = Some(crate::builders::distance(self.max_width_mm));
        } else {
            wanted.mode = PadTeardropMode::PtmDisabled as i32;
        }
        wanted
    }
}

/// True when two teardrop settings are the same to KiCad, which stores the
/// ratios as doubles and the lengths in whole nanometres.
fn same_teardrop_settings(
    left: &kiapi::board::types::PadTeardropSettings,
    right: &kiapi::board::types::PadTeardropSettings,
) -> bool {
    let close = |a: f64, b: f64| (a - b).abs() < 1e-6;
    left.mode == right.mode
        && left.curved_edges == right.curved_edges
        && left.allow_multiple_track_segments == right.allow_multiple_track_segments
        && left.prefer_zone_connection == right.prefer_zone_connection
        && left.max_length == right.max_length
        && left.max_width == right.max_width
        && close(left.best_length_ratio, right.best_length_ratio)
        && close(left.best_width_ratio, right.best_width_ratio)
        && close(left.max_track_width_ratio, right.max_track_width_ratio)
}

impl KiCadIpcClient {
    /// Switch teardrops on or off for the selected pads and vias of an open
    /// board, as one undo step.
    ///
    /// KiCad 10.0.9 builds or removes the teardrop zones itself when the
    /// commit is pushed. Pads are sent inside their whole footprint: KiCad
    /// refuses a pad on its own, and a pad sent with its footprint as the
    /// container is reported as updated but not reliably changed.
    pub fn set_teardrops_in(
        &self,
        document: DocumentSpecifier,
        request: &TeardropRequest,
    ) -> Result<TeardropWrite> {
        use kiapi::board::types::{FootprintInstance, Pad, PadType, Via};
        use prost::Message;

        let mut wanted_by_id = std::collections::BTreeMap::new();
        let mut updates = Vec::new();
        let mut outcome = TeardropOutcome::default();

        if request.pads {
            let footprints =
                self.get_items_in(document.clone(), KiCadObjectType::KotPcbFootprint)?;
            for item in &footprints {
                if !crate::builders::any_is(item, "kiapi.board.types.FootprintInstance") {
                    continue;
                }
                let mut footprint = FootprintInstance::decode(item.value.as_slice())
                    .context("KiCad returned an unreadable footprint instance")?;
                let Some(definition) = footprint.definition.as_mut() else {
                    continue;
                };
                let mut footprint_changed = false;
                for child in definition.items.iter_mut() {
                    if !crate::builders::any_is(child, "kiapi.board.types.Pad") {
                        continue;
                    }
                    let mut pad = Pad::decode(child.value.as_slice())
                        .context("KiCad returned an unreadable pad")?;
                    if pad.r#type == PadType::PtNpth as i32
                        || !request.selects_net(pad.net.as_ref())
                    {
                        continue;
                    }
                    let Some(current) = pad.teardrop.as_ref() else {
                        return Ok(TeardropWrite::NotInThisKiCad);
                    };
                    let wanted = request.applied_to(current);
                    if same_teardrop_settings(current, &wanted) {
                        outcome.already_as_requested += 1;
                        continue;
                    }
                    let id = pad
                        .id
                        .as_ref()
                        .map(|id| id.value.clone())
                        .unwrap_or_default();
                    wanted_by_id.insert(id, wanted);
                    pad.teardrop = Some(wanted);
                    *child = crate::builders::pack_any(&pad, "kiapi.board.types.Pad");
                    outcome.pads_changed += 1;
                    footprint_changed = true;
                }
                if footprint_changed {
                    updates.push(crate::builders::pack_any(
                        &footprint,
                        "kiapi.board.types.FootprintInstance",
                    ));
                }
            }
        }

        if request.vias {
            for item in &self.get_items_in(document.clone(), KiCadObjectType::KotPcbVia)? {
                if !crate::builders::any_is(item, "kiapi.board.types.Via") {
                    continue;
                }
                let mut via = Via::decode(item.value.as_slice())
                    .context("KiCad returned an unreadable via")?;
                if !request.selects_net(via.net.as_ref()) {
                    continue;
                }
                let Some(current) = via.teardrop.as_ref() else {
                    return Ok(TeardropWrite::NotInThisKiCad);
                };
                let wanted = request.applied_to(current);
                if same_teardrop_settings(current, &wanted) {
                    outcome.already_as_requested += 1;
                    continue;
                }
                let id = via
                    .id
                    .as_ref()
                    .map(|id| id.value.clone())
                    .unwrap_or_default();
                wanted_by_id.insert(id, wanted);
                via.teardrop = Some(wanted);
                updates.push(crate::builders::pack_any(&via, "kiapi.board.types.Via"));
                outcome.vias_changed += 1;
            }
        }

        outcome.teardrop_zones_before = self.count_teardrop_zones_in(document.clone())?;
        if updates.is_empty() {
            outcome.teardrop_zones_after = outcome.teardrop_zones_before;
            return Ok(TeardropWrite::Applied(outcome));
        }

        let description = if request.enable {
            "Add teardrops"
        } else {
            "Remove teardrops"
        };
        let update_document = document.clone();
        self.run_commit(description, move |client| {
            client.update_items_in(update_document, updates)
        })?;

        // KiCad's reply to an update is the item as sent, so the proof is a
        // fresh read of every pad and via that was changed.
        let mut seen = std::collections::BTreeSet::new();
        let after = self.get_items_of_types_in(
            document.clone(),
            &[KiCadObjectType::KotPcbPad, KiCadObjectType::KotPcbVia],
        )?;
        for item in &after {
            let (id, teardrop) = if crate::builders::any_is(item, "kiapi.board.types.Pad") {
                let pad = Pad::decode(item.value.as_slice())
                    .context("KiCad returned an unreadable pad")?;
                (pad.id, pad.teardrop)
            } else if crate::builders::any_is(item, "kiapi.board.types.Via") {
                let via = Via::decode(item.value.as_slice())
                    .context("KiCad returned an unreadable via")?;
                (via.id, via.teardrop)
            } else {
                continue;
            };
            let id = id.map(|id| id.value).unwrap_or_default();
            let Some(wanted) = wanted_by_id.get(&id) else {
                continue;
            };
            seen.insert(id.clone());
            if !teardrop.is_some_and(|now| same_teardrop_settings(&now, wanted)) {
                outcome.not_applied.push(id);
            }
        }
        outcome.not_applied.extend(
            wanted_by_id
                .keys()
                .filter(|id| !seen.contains(*id))
                .cloned(),
        );
        outcome.not_applied.sort();
        outcome.teardrop_zones_after = self.count_teardrop_zones_in(document)?;
        Ok(TeardropWrite::Applied(outcome))
    }

    /// How many teardrop zones the open board holds now.
    pub fn count_teardrop_zones_in(&self, document: DocumentSpecifier) -> Result<usize> {
        use prost::Message;
        let zones = self.get_items_in(document, KiCadObjectType::KotPcbZone)?;
        Ok(zones
            .iter()
            .filter(|item| crate::builders::any_is(item, "kiapi.board.types.Zone"))
            .filter_map(|item| kiapi::board::types::Zone::decode(item.value.as_slice()).ok())
            .filter(|zone| zone.r#type == kiapi::board::types::ZoneType::ZtTeardrop as i32)
            .count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiapi::board::types::{Net, PadTeardropMode, PadTeardropSettings};

    fn request(enable: bool) -> TeardropRequest {
        TeardropRequest {
            enable,
            vias: true,
            pads: true,
            nets: Vec::new(),
            length_ratio: 0.6,
            max_length_mm: 1.5,
            width_ratio: 0.9,
            max_width_mm: 2.5,
            curved: true,
        }
    }

    fn kicad_defaults() -> PadTeardropSettings {
        PadTeardropSettings {
            mode: PadTeardropMode::PtmDisabled as i32,
            curved_edges: false,
            allow_multiple_track_segments: true,
            prefer_zone_connection: true,
            max_length: Some(crate::builders::distance(1.0)),
            max_width: Some(crate::builders::distance(2.0)),
            best_length_ratio: 0.5,
            best_width_ratio: 1.0,
            max_track_width_ratio: 0.9,
        }
    }

    #[test]
    fn switching_on_sets_the_shape_and_keeps_the_other_settings() {
        let wanted = request(true).applied_to(&kicad_defaults());
        assert_eq!(wanted.mode, PadTeardropMode::PtmEnabled as i32);
        assert!(wanted.curved_edges);
        assert_eq!(wanted.best_length_ratio, 0.6);
        assert_eq!(wanted.best_width_ratio, 0.9);
        assert_eq!(wanted.max_length.unwrap().value_nm, 1_500_000);
        assert_eq!(wanted.max_width.unwrap().value_nm, 2_500_000);
        assert!(wanted.allow_multiple_track_segments && wanted.prefer_zone_connection);
        assert_eq!(wanted.max_track_width_ratio, 0.9);
    }

    #[test]
    fn switching_off_changes_only_the_mode() {
        let on = request(true).applied_to(&kicad_defaults());
        let off = request(false).applied_to(&on);
        assert_eq!(off.mode, PadTeardropMode::PtmDisabled as i32);
        assert_eq!(
            PadTeardropSettings {
                mode: on.mode,
                ..off
            },
            on
        );
        assert!(!same_teardrop_settings(&on, &off));
        assert!(same_teardrop_settings(
            &off,
            &request(false).applied_to(&off)
        ));
    }

    #[test]
    fn only_items_on_a_selected_net_are_chosen() {
        let net = |name: &str| Net {
            name: name.to_string(),
            ..Default::default()
        };
        let every_net = request(true);
        assert!(every_net.selects_net(Some(&net("GND"))));
        assert!(!every_net.selects_net(Some(&net(""))));
        assert!(!every_net.selects_net(None));
        let one_net = TeardropRequest {
            nets: vec!["GND".to_string()],
            ..request(true)
        };
        assert!(one_net.selects_net(Some(&net("GND"))));
        assert!(!one_net.selects_net(Some(&net("SIG1"))));
    }
}
