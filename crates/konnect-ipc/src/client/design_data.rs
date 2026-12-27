//! Board data KiCad 10.0.7 and later expose beyond geometry: design variants,
//! per-footprint variant overrides, embedded files, the symbol units behind a
//! footprint, a pad's fabrication property, zone-connection overrides and a
//! via's "free" flag.
//!
//! Everything here is an extra `impl` block on [`KiCadIpcClient`]. A KiCad
//! that predates a command answers `AS_UNHANDLED`; the variant and
//! embedded-file readers turn that into `Ok(None)` so a caller can say
//! "this KiCad does not have it" instead of reporting a failure.

use super::{
    footprint_reference, kiid_value, layer_enum_to_name, unpack_required, ApiStatusError,
    KiCadIpcClient,
};
use crate::gen::kiapi;
use crate::types::IpcVia;
use anyhow::{Context, Result};
use prost::Message;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Document = kiapi::common::types::DocumentSpecifier;

/// One named design variant of a board. The default (base) variant has no
/// name and is never listed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcDesignVariant {
    pub name: String,
    pub description: String,
}

/// The variants a board defines and the one its editor shows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcVariantRegistry {
    pub variants: Vec<IpcDesignVariant>,
    /// `None` while the default variant is active.
    pub current: Option<String>,
}

/// What one variant changes on one footprint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcFootprintVariant {
    pub variant: String,
    pub do_not_populate: bool,
    pub exclude_from_bom: bool,
    pub exclude_from_position_files: bool,
    /// Field values this variant replaces, by field name.
    pub fields: BTreeMap<String, String>,
}

/// One unit of the schematic symbol behind a footprint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcSymbolUnit {
    pub name: String,
    pub pin_numbers: Vec<String>,
}

/// A file embedded in a board or in a footprint, without its payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcEmbeddedFile {
    pub name: String,
    /// `font`, `model`, `datasheet`, `worksheet`, `other` or `unknown`.
    pub file_type: String,
    /// KiCad's MurmurHash3 of the uncompressed content.
    pub data_hash: String,
    /// Size of the stored (compressed, base64) payload in bytes.
    pub stored_bytes: usize,
}

/// The variant-related state of one placed footprint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcFootprintDesignData {
    pub reference: String,
    pub uuid: String,
    /// The base (default variant) flags, which a variant overrides.
    pub do_not_populate: bool,
    pub exclude_from_bom: bool,
    pub exclude_from_position_files: bool,
    pub variants: Vec<IpcFootprintVariant>,
    pub symbol_units: Vec<IpcSymbolUnit>,
    pub embedded_files: Vec<IpcEmbeddedFile>,
}

/// Requested changes to what one variant overrides on one footprint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FootprintVariantEdit {
    pub variant: String,
    /// Drop the footprint's record for this variant first. With nothing else
    /// requested, that returns the footprint to its base state in the variant.
    pub reset: bool,
    pub do_not_populate: Option<bool>,
    pub exclude_from_bom: Option<bool>,
    pub exclude_from_position_files: Option<bool>,
    /// Field overrides to set, as `(field name, value)`.
    pub set_fields: Vec<(String, String)>,
    /// Field overrides to remove, by field name.
    pub clear_fields: Vec<String>,
}

impl FootprintVariantEdit {
    /// Whether anything is requested beyond dropping the existing record.
    fn changes_something(&self) -> bool {
        self.do_not_populate.is_some()
            || self.exclude_from_bom.is_some()
            || self.exclude_from_position_files.is_some()
            || !self.set_fields.is_empty()
            || !self.clear_fields.is_empty()
    }
}

/// The kind of an embedded file, as KiCad classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedFileKind {
    Other,
    Font,
    Model,
    Worksheet,
    Datasheet,
}

impl EmbeddedFileKind {
    /// Parse the name a tool argument uses.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "other" => Self::Other,
            "font" => Self::Font,
            "model" => Self::Model,
            "worksheet" => Self::Worksheet,
            "datasheet" => Self::Datasheet,
            _ => return None,
        })
    }

    /// The kind KiCad's own "embed file" dialog would pick for this file
    /// extension (without the dot, any case).
    pub fn from_extension(extension: &str) -> Self {
        match extension.to_ascii_lowercase().as_str() {
            "ttf" | "otf" | "woff" | "woff2" => Self::Font,
            "stp" | "step" | "stpz" | "wrl" | "wrz" => Self::Model,
            "pdf" => Self::Datasheet,
            "kicad_wks" => Self::Worksheet,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Other => "other",
            Self::Font => "font",
            Self::Model => "model",
            Self::Worksheet => "worksheet",
            Self::Datasheet => "datasheet",
        }
    }

    fn to_proto(self) -> kiapi::common::types::EmbeddedFileType {
        use kiapi::common::types::EmbeddedFileType;
        match self {
            Self::Other => EmbeddedFileType::EftOther,
            Self::Font => EmbeddedFileType::EftFont,
            Self::Model => EmbeddedFileType::EftModel,
            Self::Worksheet => EmbeddedFileType::EftWorksheet,
            Self::Datasheet => EmbeddedFileType::EftDatasheet,
        }
    }
}

/// A pad's fabrication property and zone-connection overrides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcPadFabrication {
    pub uuid: String,
    pub number: String,
    /// One of [`PAD_FAB_PROPERTIES`], or `unknown`.
    pub fab_property: String,
    pub zone_layer_overrides: Vec<IpcZoneLayerOverride>,
}

/// What KiCad 10.0.7 and later report about a footprint's pads beyond their
/// geometry, and (10.0.8 and later) the symbol units behind the footprint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcFootprintPadExtras {
    pub pads: Vec<IpcPadFabrication>,
    pub symbol_units: Vec<IpcSymbolUnit>,
}

/// How an item connects to zones on one layer, where KiCad has decided it.
/// KiCad documents this as an implementation detail, so it is reported and
/// never set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcZoneLayerOverride {
    pub layer: String,
    /// `force_flashed`, `force_no_zone_connection` or `unknown`.
    pub connection: String,
}

/// The fields of a via that KiCad 10.0.7 added.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcViaExtras {
    pub uuid: String,
    /// A free via keeps its own net: KiCad does not re-net it from the
    /// copper it lands on or when the netlist changes.
    pub is_free: bool,
    pub zone_layer_overrides: Vec<IpcZoneLayerOverride>,
}

/// A via to create, for [`KiCadIpcClient::add_via_with_free_flag_in`].
#[derive(Debug, Clone, PartialEq)]
pub struct FreeViaRequest<'a> {
    pub net_name: &'a str,
    pub x_mm: f64,
    pub y_mm: f64,
    pub drill_mm: f64,
    pub size_mm: f64,
    pub kind: crate::builders::ViaKind,
    pub start_layer: &'a str,
    pub end_layer: &'a str,
    pub is_free: bool,
}

/// The fabrication properties a pad can carry, by the name tools use.
pub const PAD_FAB_PROPERTIES: [&str; 9] = [
    "none",
    "bga",
    "fiducial_global",
    "fiducial_local",
    "testpoint",
    "heatsink",
    "castellated",
    "mechanical",
    "pressfit",
];

fn pad_fab_property_name(value: i32) -> &'static str {
    use kiapi::board::types::PadFabricationProperty as Property;
    match Property::try_from(value) {
        Ok(Property::PfpNone) => "none",
        Ok(Property::PfpBga) => "bga",
        Ok(Property::PfpFiducialGlobal) => "fiducial_global",
        Ok(Property::PfpFiducialLocal) => "fiducial_local",
        Ok(Property::PfpTestpoint) => "testpoint",
        Ok(Property::PfpHeatsink) => "heatsink",
        Ok(Property::PfpCastellated) => "castellated",
        Ok(Property::PfpMechanical) => "mechanical",
        Ok(Property::PfpPressfit) => "pressfit",
        Ok(Property::PfpUnknown) | Err(_) => "unknown",
    }
}

fn pad_fab_property_from_name(name: &str) -> Option<kiapi::board::types::PadFabricationProperty> {
    use kiapi::board::types::PadFabricationProperty as Property;
    Some(match name {
        "none" => Property::PfpNone,
        "bga" => Property::PfpBga,
        "fiducial_global" => Property::PfpFiducialGlobal,
        "fiducial_local" => Property::PfpFiducialLocal,
        "testpoint" => Property::PfpTestpoint,
        "heatsink" => Property::PfpHeatsink,
        "castellated" => Property::PfpCastellated,
        "mechanical" => Property::PfpMechanical,
        "pressfit" => Property::PfpPressfit,
        _ => return None,
    })
}

fn zone_layer_overrides(
    entries: &[kiapi::board::types::ZoneLayerOverrideEntry],
) -> Vec<IpcZoneLayerOverride> {
    use kiapi::board::types::ZoneLayerOverride as Override;
    entries
        .iter()
        // "No override" is every layer's default and says nothing.
        .filter(|entry| entry.r#override != Override::ZloNone as i32)
        .map(|entry| IpcZoneLayerOverride {
            layer: layer_enum_to_name(entry.layer).to_string(),
            connection: match Override::try_from(entry.r#override) {
                Ok(Override::ZloForceFlashed) => "force_flashed",
                Ok(Override::ZloForceNoZoneConnection) => "force_no_zone_connection",
                _ => "unknown",
            }
            .to_string(),
        })
        .collect()
}

fn embedded_file_type_name(value: i32) -> &'static str {
    use kiapi::common::types::EmbeddedFileType;
    match EmbeddedFileType::try_from(value) {
        Ok(EmbeddedFileType::EftOther) => "other",
        Ok(EmbeddedFileType::EftFont) => "font",
        Ok(EmbeddedFileType::EftModel) => "model",
        Ok(EmbeddedFileType::EftWorksheet) => "worksheet",
        Ok(EmbeddedFileType::EftDatasheet) => "datasheet",
        Ok(EmbeddedFileType::EftUnknown) | Err(_) => "unknown",
    }
}

fn embedded_file_summaries(files: &kiapi::common::types::EmbeddedFiles) -> Vec<IpcEmbeddedFile> {
    files
        .files
        .iter()
        .map(|file| IpcEmbeddedFile {
            name: file.name.clone(),
            file_type: embedded_file_type_name(file.r#type).to_string(),
            data_hash: file.data_hash.clone(),
            stored_bytes: file.data.len(),
        })
        .collect()
}

fn footprint_design_data(
    footprint: &kiapi::board::types::FootprintInstance,
) -> IpcFootprintDesignData {
    let attributes = footprint.attributes.as_ref();
    let mut variants = footprint
        .variants
        .iter()
        .map(|variant| IpcFootprintVariant {
            variant: variant.name.clone(),
            do_not_populate: variant.do_not_populate,
            exclude_from_bom: variant.exclude_from_bill_of_materials,
            exclude_from_position_files: variant.exclude_from_position_files,
            fields: variant
                .fields
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        })
        .collect::<Vec<_>>();
    variants.sort_by(|a, b| a.variant.cmp(&b.variant));
    IpcFootprintDesignData {
        reference: footprint_reference(footprint).to_string(),
        uuid: kiid_value(footprint.id.clone()),
        do_not_populate: attributes.is_some_and(|a| a.do_not_populate),
        exclude_from_bom: attributes.is_some_and(|a| a.exclude_from_bill_of_materials),
        exclude_from_position_files: attributes.is_some_and(|a| a.exclude_from_position_files),
        variants,
        symbol_units: symbol_units(footprint),
        embedded_files: footprint
            .embedded_files
            .as_ref()
            .map(embedded_file_summaries)
            .unwrap_or_default(),
    }
}

fn symbol_units(footprint: &kiapi::board::types::FootprintInstance) -> Vec<IpcSymbolUnit> {
    footprint
        .symbol_units
        .iter()
        .map(|unit| IpcSymbolUnit {
            name: unit.name.clone(),
            pin_numbers: unit.pin_numbers.clone(),
        })
        .collect()
}

/// `Ok(None)` when KiCad answered that it has no handler for the command,
/// which is how a KiCad older than the command says so.
fn none_if_unhandled<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if ApiStatusError::from_error(&error).is_some_and(ApiStatusError::is_unsupported) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Wrap `content` in a zstd frame made of stored (raw) blocks.
///
/// KiCad keeps an embedded file as a base64 zstd frame and refuses one whose
/// frame does not declare its content size. Stored blocks are valid zstd that
/// any decoder reads, and need no compressor here; the cost is that the
/// payload is not made smaller.
pub fn zstd_stored_frame(content: &[u8]) -> Vec<u8> {
    /// A zstd block holds at most 128 KiB.
    const BLOCK_BYTES: usize = 128 * 1024;
    const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    /// Single segment, 8-byte content size, no checksum, no dictionary.
    const FRAME_HEADER_DESCRIPTOR: u8 = 0b1110_0000;

    let block_count = content.len().div_ceil(BLOCK_BYTES).max(1);
    let mut frame = Vec::with_capacity(content.len() + 13 + 3 * block_count);
    frame.extend_from_slice(&MAGIC);
    frame.push(FRAME_HEADER_DESCRIPTOR);
    frame.extend_from_slice(&(content.len() as u64).to_le_bytes());
    let mut blocks = content.chunks(BLOCK_BYTES).peekable();
    if blocks.peek().is_none() {
        // An empty frame still needs its one, last, empty block.
        frame.extend_from_slice(&[1, 0, 0]);
    }
    while let Some(block) = blocks.next() {
        let is_last = u32::from(blocks.peek().is_none());
        // Bit 0: last block. Bits 1-2: block type, 0 = raw. Bits 3-23: size.
        let header = is_last | ((block.len() as u32) << 3);
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(block);
    }
    frame
}

impl KiCadIpcClient {
    /// The board's named variants and the active one. `Ok(None)` when this
    /// KiCad has no variant commands (before 10.0.7).
    pub fn get_variant_registry_in(
        &self,
        document: Document,
    ) -> Result<Option<IpcVariantRegistry>> {
        let command = kiapi::common::commands::GetVariants {
            document: Some(document.clone()),
        };
        let Some(response) =
            none_if_unhandled(self.send_command(&command, "kiapi.common.commands.GetVariants"))?
        else {
            return Ok(None);
        };
        let response: kiapi::common::commands::VariantsResponse =
            unpack_required(response, "GetVariants")?;
        let command = kiapi::common::commands::GetCurrentVariant {
            document: Some(document),
        };
        let current: kiapi::common::commands::CurrentVariantResponse = unpack_required(
            self.send_command(&command, "kiapi.common.commands.GetCurrentVariant")?,
            "GetCurrentVariant",
        )?;
        Ok(Some(IpcVariantRegistry {
            variants: response
                .variants
                .into_iter()
                .map(|variant| IpcDesignVariant {
                    name: variant.name,
                    description: variant.description,
                })
                .collect(),
            current: current.name.filter(|name| !name.is_empty()),
        }))
    }

    /// Add a variant to the board. KiCad refuses a name already in use,
    /// compared without regard to case.
    pub fn add_variant_in(
        &self,
        document: Document,
        name: &str,
        description: Option<&str>,
    ) -> Result<()> {
        let command = kiapi::common::commands::AddVariant {
            document: Some(document),
            name: name.to_string(),
            description: description.map(str::to_string),
        };
        self.send_command(&command, "kiapi.common.commands.AddVariant")?;
        Ok(())
    }

    /// Copy a variant and every footprint override it holds to a new name.
    pub fn copy_variant_in(
        &self,
        document: Document,
        source: &str,
        new_name: &str,
        new_description: Option<&str>,
    ) -> Result<()> {
        let command = kiapi::common::commands::CopyVariant {
            document: Some(document),
            old_name: source.to_string(),
            new_name: new_name.to_string(),
            new_description: new_description.map(str::to_string),
        };
        self.send_command(&command, "kiapi.common.commands.CopyVariant")?;
        Ok(())
    }

    /// Rename a variant, carrying its footprint overrides along.
    pub fn rename_variant_in(&self, document: Document, name: &str, new_name: &str) -> Result<()> {
        let command = kiapi::common::commands::RenameVariant {
            document: Some(document),
            old_name: name.to_string(),
            new_name: new_name.to_string(),
        };
        self.send_command(&command, "kiapi.common.commands.RenameVariant")?;
        Ok(())
    }

    /// Delete a variant and every footprint override it holds.
    pub fn delete_variant_in(&self, document: Document, name: &str) -> Result<()> {
        let command = kiapi::common::commands::DeleteVariant {
            document: Some(document),
            name: name.to_string(),
        };
        self.send_command(&command, "kiapi.common.commands.DeleteVariant")?;
        Ok(())
    }

    /// Replace a variant's description.
    pub fn set_variant_description_in(
        &self,
        document: Document,
        name: &str,
        description: &str,
    ) -> Result<()> {
        let command = kiapi::common::commands::SetVariantDescription {
            document: Some(document),
            name: name.to_string(),
            description: description.to_string(),
        };
        self.send_command(&command, "kiapi.common.commands.SetVariantDescription")?;
        Ok(())
    }

    /// Make a variant the one the editor shows; `None` selects the default.
    pub fn set_current_variant_in(&self, document: Document, name: Option<&str>) -> Result<()> {
        let command = kiapi::common::commands::SetCurrentVariant {
            document: Some(document),
            name: name.map(str::to_string),
        };
        self.send_command(&command, "kiapi.common.commands.SetCurrentVariant")?;
        Ok(())
    }

    /// Variant overrides, symbol units and embedded files of every placed
    /// footprint, in KiCad's order.
    pub fn get_footprint_design_data_in(
        &self,
        document: Document,
    ) -> Result<Vec<IpcFootprintDesignData>> {
        let items = self.get_items_in(
            document,
            kiapi::common::types::KiCadObjectType::KotPcbFootprint,
        )?;
        Ok(items
            .iter()
            .filter_map(|item| {
                kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).ok()
            })
            .map(|footprint| footprint_design_data(&footprint))
            .collect())
    }

    /// Change what one variant overrides on the footprint with this
    /// reference, and return the footprint's variant data read back
    /// afterwards. The caller checks that the board defines the variant:
    /// KiCad stores an override for any name it is given.
    pub fn set_footprint_variant_in(
        &self,
        document: Document,
        reference: &str,
        edit: &FootprintVariantEdit,
    ) -> Result<IpcFootprintDesignData> {
        let mut footprint = self.find_footprint_instance_in(document.clone(), reference)?;
        let uuid = kiid_value(footprint.id.clone());
        if edit.reset {
            footprint
                .variants
                .retain(|variant| !variant.name.eq_ignore_ascii_case(&edit.variant));
        }
        if edit.changes_something() {
            let index = match footprint
                .variants
                .iter()
                .position(|variant| variant.name.eq_ignore_ascii_case(&edit.variant))
            {
                Some(index) => index,
                None => {
                    // A new record starts from the footprint's base flags, so
                    // a flag that is not asked for stays what it already is.
                    let attributes = footprint.attributes.clone().unwrap_or_default();
                    footprint
                        .variants
                        .push(kiapi::board::types::FootprintVariant {
                            name: edit.variant.clone(),
                            do_not_populate: attributes.do_not_populate,
                            exclude_from_bill_of_materials: attributes
                                .exclude_from_bill_of_materials,
                            exclude_from_position_files: attributes.exclude_from_position_files,
                            fields: Default::default(),
                        });
                    footprint.variants.len() - 1
                }
            };
            let variant = &mut footprint.variants[index];
            if let Some(value) = edit.do_not_populate {
                variant.do_not_populate = value;
            }
            if let Some(value) = edit.exclude_from_bom {
                variant.exclude_from_bill_of_materials = value;
            }
            if let Some(value) = edit.exclude_from_position_files {
                variant.exclude_from_position_files = value;
            }
            for name in &edit.clear_fields {
                variant.fields.remove(name);
            }
            for (name, value) in &edit.set_fields {
                variant.fields.insert(name.clone(), value.clone());
            }
        }
        self.update_items_in(
            document.clone(),
            vec![crate::builders::pack_any(
                &footprint,
                "kiapi.board.types.FootprintInstance",
            )],
        )?;
        self.get_footprint_design_data_in(document)?
            .into_iter()
            .find(|data| data.uuid == uuid)
            .with_context(|| {
                format!("footprint '{reference}' was not found again after KiCad accepted the edit")
            })
    }

    /// The files embedded in the board itself. `Ok(None)` when this KiCad
    /// has no embedded-file commands (before 10.0.7).
    pub fn get_embedded_files_in(
        &self,
        document: Document,
    ) -> Result<Option<Vec<IpcEmbeddedFile>>> {
        Ok(self
            .get_embedded_file_payloads_in(document)?
            .map(|files| embedded_file_summaries(&files)))
    }

    fn get_embedded_file_payloads_in(
        &self,
        document: Document,
    ) -> Result<Option<kiapi::common::types::EmbeddedFiles>> {
        let command = kiapi::board::commands::GetEmbeddedFiles {
            board: Some(document),
        };
        let Some(response) = none_if_unhandled(
            self.send_command(&command, "kiapi.board.commands.GetEmbeddedFiles"),
        )?
        else {
            return Ok(None);
        };
        Ok(Some(unpack_required(response, "GetEmbeddedFiles")?))
    }

    /// Embed a file in the board under `name`. `encoded_payload` is the
    /// base64 text of a zstd frame of the content (see
    /// [`zstd_stored_frame`]); KiCad computes the integrity hash itself.
    ///
    /// With `replace`, a file already embedded under that name is replaced;
    /// without it the caller has already established the name is free, since
    /// KiCad silently keeps the old file when asked to add a duplicate.
    pub fn add_embedded_file_in(
        &self,
        document: Document,
        name: &str,
        kind: EmbeddedFileKind,
        encoded_payload: Vec<u8>,
        replace: bool,
    ) -> Result<()> {
        let file = kiapi::common::types::EmbeddedFile {
            name: name.to_string(),
            r#type: kind.to_proto() as i32,
            data: encoded_payload,
            data_hash: String::new(),
        };
        if replace {
            let mut files = self
                .get_embedded_file_payloads_in(document.clone())?
                .context("this KiCad has no embedded-file commands")?;
            files.files.retain(|existing| existing.name != name);
            files.files.push(file);
            return self.set_embedded_files_in(document, files);
        }
        let command = kiapi::board::commands::AddEmbeddedFiles {
            board: Some(document),
            files: Some(kiapi::common::types::EmbeddedFiles { files: vec![file] }),
        };
        self.send_command(&command, "kiapi.board.commands.AddEmbeddedFiles")?;
        Ok(())
    }

    /// Remove the board's embedded file called `name`. `Ok(false)` when no
    /// file has that name and nothing was sent.
    pub fn remove_embedded_file_in(&self, document: Document, name: &str) -> Result<bool> {
        let mut files = self
            .get_embedded_file_payloads_in(document.clone())?
            .context("this KiCad has no embedded-file commands")?;
        let before = files.files.len();
        files.files.retain(|existing| existing.name != name);
        if files.files.len() == before {
            return Ok(false);
        }
        self.set_embedded_files_in(document, files)?;
        Ok(true)
    }

    fn set_embedded_files_in(
        &self,
        document: Document,
        files: kiapi::common::types::EmbeddedFiles,
    ) -> Result<()> {
        let command = kiapi::board::commands::SetEmbeddedFiles {
            board: Some(document),
            files: Some(files),
        };
        self.send_command(&command, "kiapi.board.commands.SetEmbeddedFiles")?;
        Ok(())
    }

    /// Fabrication property and zone-connection overrides of the pads of the
    /// footprint with this reference, and the symbol units behind it;
    /// `Ok(None)` when no footprint has that reference.
    pub fn get_footprint_pad_extras_in(
        &self,
        document: Document,
        reference: &str,
    ) -> Result<Option<IpcFootprintPadExtras>> {
        let items = self.get_items_in(
            document,
            kiapi::common::types::KiCadObjectType::KotPcbFootprint,
        )?;
        Ok(items
            .iter()
            .filter_map(|item| {
                kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).ok()
            })
            .find(|footprint| footprint_reference(footprint) == reference)
            .map(|footprint| IpcFootprintPadExtras {
                pads: pad_fabrication(&footprint),
                symbol_units: symbol_units(&footprint),
            }))
    }

    /// Set the fabrication property of pads of the footprint with this
    /// reference, as `(pad number, property name)`, in one KiCad undo step.
    /// Every pad carrying a named number is changed. Returns the footprint's
    /// pads read back afterwards.
    pub fn set_pad_fab_properties_in(
        &self,
        document: Document,
        reference: &str,
        changes: &[(String, String)],
    ) -> Result<Vec<IpcPadFabrication>> {
        let mut footprint = self.find_footprint_instance_in(document.clone(), reference)?;
        let definition = footprint
            .definition
            .as_mut()
            .with_context(|| format!("footprint '{reference}' has no definition"))?;
        for (number, property) in changes {
            let property = pad_fab_property_from_name(property)
                .with_context(|| format!("'{property}' is not a pad fabrication property"))?;
            let mut matched = false;
            for child in &mut definition.items {
                if !crate::builders::any_is(child, "kiapi.board.types.Pad") {
                    continue;
                }
                let mut pad = kiapi::board::types::Pad::decode(child.value.as_slice())
                    .with_context(|| format!("footprint '{reference}' has an unreadable pad"))?;
                if pad.number != *number {
                    continue;
                }
                matched = true;
                pad.fab_property = property as i32;
                *child = crate::builders::pack_any(&pad, "kiapi.board.types.Pad");
            }
            if !matched {
                anyhow::bail!(
                    "footprint '{reference}' has no pad '{number}'; no pad fabrication property was changed"
                );
            }
        }
        self.update_items_in(
            document.clone(),
            vec![crate::builders::pack_any(
                &footprint,
                "kiapi.board.types.FootprintInstance",
            )],
        )?;
        self.get_footprint_pad_extras_in(document, reference)?
            .map(|extras| extras.pads)
            .with_context(|| {
                format!("footprint '{reference}' was not found again after KiCad accepted the edit")
            })
    }

    /// The free flag and zone-connection overrides of every via.
    pub fn get_via_extras_in(&self, document: Document) -> Result<Vec<IpcViaExtras>> {
        let items =
            self.get_items_in(document, kiapi::common::types::KiCadObjectType::KotPcbVia)?;
        Ok(items
            .iter()
            .filter(|item| crate::builders::any_is(item, "kiapi.board.types.Via"))
            .filter_map(|item| kiapi::board::types::Via::decode(item.value.as_slice()).ok())
            .map(|via| IpcViaExtras {
                uuid: kiid_value(via.id.clone()),
                is_free: via.is_free,
                zone_layer_overrides: zone_layer_overrides(&via.zone_layer_overrides),
            })
            .collect())
    }

    /// As [`KiCadIpcClient::add_via_spanning_in`], creating the via with its
    /// free flag as requested. Returns the via and its flag as the board
    /// holds them afterwards (`None` if KiCad returned no item).
    pub fn add_via_with_free_flag_in(
        &self,
        document: Document,
        request: &FreeViaRequest<'_>,
    ) -> Result<Option<(IpcVia, IpcViaExtras)>> {
        let span = self.copper_span_in(document.clone(), request.start_layer, request.end_layer)?;
        let net_code = self.resolve_net_code_in(document.clone(), request.net_name)?;
        let mut via = crate::builders::build_via_spanning(
            request.net_name,
            net_code,
            request.x_mm,
            request.y_mm,
            request.drill_mm,
            request.size_mm,
            request.kind,
            &span,
        );
        via.is_free = request.is_free;
        let created = self.create_items_in_returning(
            document.clone(),
            vec![crate::builders::pack_any(&via, "kiapi.board.types.Via")],
        )?;
        let Some(uuid) = created
            .iter()
            .filter_map(|item| kiapi::board::types::Via::decode(item.value.as_slice()).ok())
            .map(|via| kiid_value(via.id))
            .next()
        else {
            return Ok(None);
        };
        let Some(via) = self
            .get_vias_in(document.clone(), None)?
            .into_iter()
            .find(|via| via.uuid == uuid)
        else {
            return Ok(None);
        };
        let extras = self
            .get_via_extras_in(document)?
            .into_iter()
            .find(|extras| extras.uuid == uuid);
        Ok(extras.map(|extras| (via, extras)))
    }
}

fn pad_fabrication(footprint: &kiapi::board::types::FootprintInstance) -> Vec<IpcPadFabrication> {
    let Some(definition) = footprint.definition.as_ref() else {
        return Vec::new();
    };
    definition
        .items
        .iter()
        .filter(|child| crate::builders::any_is(child, "kiapi.board.types.Pad"))
        .filter_map(|child| kiapi::board::types::Pad::decode(child.value.as_slice()).ok())
        .map(|pad| IpcPadFabrication {
            uuid: kiid_value(pad.id.clone()),
            number: pad.number.clone(),
            fab_property: pad_fab_property_name(pad.fab_property).to_string(),
            zone_layer_overrides: zone_layer_overrides(&pad.zone_layer_overrides),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_frame_declares_its_size_and_chains_its_blocks() {
        let content = vec![7u8; 128 * 1024 + 5];
        let frame = zstd_stored_frame(&content);
        assert_eq!(&frame[..4], &[0x28, 0xB5, 0x2F, 0xFD]);
        assert_eq!(frame[4], 0xE0);
        assert_eq!(
            u64::from_le_bytes(frame[5..13].try_into().unwrap()),
            content.len() as u64
        );
        // First block: not last, raw, 128 KiB.
        let first = u32::from_le_bytes([frame[13], frame[14], frame[15], 0]);
        assert_eq!(first & 1, 0);
        assert_eq!((first >> 1) & 3, 0);
        assert_eq!(first >> 3, 128 * 1024);
        // Second block: last, raw, the remaining five bytes.
        let second_at = 16 + 128 * 1024;
        let second = u32::from_le_bytes([
            frame[second_at],
            frame[second_at + 1],
            frame[second_at + 2],
            0,
        ]);
        assert_eq!(second & 1, 1);
        assert_eq!(second >> 3, 5);
        assert_eq!(frame.len(), second_at + 3 + 5);
    }

    #[test]
    fn an_empty_stored_frame_still_ends_with_a_last_block() {
        assert_eq!(
            zstd_stored_frame(&[]),
            [0x28, 0xB5, 0x2F, 0xFD, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]
        );
    }

    #[test]
    fn pad_fabrication_names_round_trip() {
        for name in PAD_FAB_PROPERTIES {
            let property = pad_fab_property_from_name(name).expect("known name");
            assert_eq!(pad_fab_property_name(property as i32), name);
        }
        assert!(pad_fab_property_from_name("unknown").is_none());
        assert_eq!(pad_fab_property_name(0), "unknown");
    }

    #[test]
    fn only_decided_zone_connections_are_reported() {
        use kiapi::board::types::{BoardLayer, ZoneLayerOverride, ZoneLayerOverrideEntry};
        let entries = [
            ZoneLayerOverrideEntry {
                layer: BoardLayer::BlFCu as i32,
                r#override: ZoneLayerOverride::ZloNone as i32,
            },
            ZoneLayerOverrideEntry {
                layer: BoardLayer::BlBCu as i32,
                r#override: ZoneLayerOverride::ZloForceFlashed as i32,
            },
        ];
        assert_eq!(
            zone_layer_overrides(&entries),
            vec![IpcZoneLayerOverride {
                layer: "B.Cu".to_string(),
                connection: "force_flashed".to_string(),
            }]
        );
    }

    #[test]
    fn a_footprint_reports_its_variants_units_and_files() {
        let footprint = kiapi::board::types::FootprintInstance {
            variants: vec![
                kiapi::board::types::FootprintVariant {
                    name: "Lite".to_string(),
                    do_not_populate: true,
                    fields: [("Value".to_string(), "10k".to_string())].into(),
                    ..Default::default()
                },
                kiapi::board::types::FootprintVariant {
                    name: "Full".to_string(),
                    ..Default::default()
                },
            ],
            symbol_units: vec![kiapi::board::types::FootprintUnitInfo {
                name: "A".to_string(),
                pin_numbers: vec!["1".to_string(), "2".to_string()],
            }],
            embedded_files: Some(kiapi::common::types::EmbeddedFiles {
                files: vec![kiapi::common::types::EmbeddedFile {
                    name: "part.step".to_string(),
                    r#type: kiapi::common::types::EmbeddedFileType::EftModel as i32,
                    data: vec![0; 12],
                    data_hash: "ABCD".to_string(),
                }],
            }),
            ..Default::default()
        };
        let data = footprint_design_data(&footprint);
        assert_eq!(
            data.variants
                .iter()
                .map(|variant| variant.variant.as_str())
                .collect::<Vec<_>>(),
            ["Full", "Lite"]
        );
        assert!(data.variants[1].do_not_populate);
        assert_eq!(data.variants[1].fields["Value"], "10k");
        assert_eq!(data.symbol_units[0].pin_numbers, ["1", "2"]);
        assert_eq!(data.embedded_files[0].file_type, "model");
        assert_eq!(data.embedded_files[0].stored_bytes, 12);
    }

    #[test]
    fn embedded_file_kinds_follow_the_extension() {
        assert_eq!(
            EmbeddedFileKind::from_extension("TTF"),
            EmbeddedFileKind::Font
        );
        assert_eq!(
            EmbeddedFileKind::from_extension("step"),
            EmbeddedFileKind::Model
        );
        assert_eq!(
            EmbeddedFileKind::from_extension("pdf"),
            EmbeddedFileKind::Datasheet
        );
        assert_eq!(
            EmbeddedFileKind::from_extension("kicad_wks"),
            EmbeddedFileKind::Worksheet
        );
        assert_eq!(
            EmbeddedFileKind::from_extension("txt"),
            EmbeddedFileKind::Other
        );
        for kind in ["other", "font", "model", "worksheet", "datasheet"] {
            assert_eq!(EmbeddedFileKind::from_name(kind).unwrap().as_str(), kind);
        }
    }
}
