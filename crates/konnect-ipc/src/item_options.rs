//! Per-item options KiCad's API gained in 10.0.7: corner smoothing of a
//! copper zone and a solder-mask opening over a track, an arc or a copper
//! graphic.
//!
//! An older KiCad does not know these fields and skips them on decode, so a
//! request that leaves them unset is byte-for-byte what it was before, and a
//! request that sets them must be checked against the read-back: the reply to
//! a create is the item as sent, not as stored.

use crate::builders::{distance, nm_to_mm};
use crate::gen::kiapi::board::types as board;
use serde::{Deserialize, Serialize};

/// How KiCad rounds the corners of a zone's filled copper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CornerMode {
    /// Corners as drawn.
    None,
    /// Corners cut off by a straight edge.
    Chamfer,
    /// Corners rounded by an arc.
    Fillet,
}

impl CornerMode {
    /// The name the tools take and report.
    pub fn as_str(self) -> &'static str {
        match self {
            CornerMode::None => "none",
            CornerMode::Chamfer => "chamfer",
            CornerMode::Fillet => "fillet",
        }
    }

    /// The mode a tool argument names, if it names one.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(CornerMode::None),
            "chamfer" => Some(CornerMode::Chamfer),
            "fillet" => Some(CornerMode::Fillet),
            _ => None,
        }
    }
}

/// Corner smoothing of a copper zone: the mode and, for a chamfer or a
/// fillet, the chamfer distance or fillet radius in mm.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CornerSmoothing {
    pub mode: CornerMode,
    /// Zero when `mode` is [`CornerMode::None`], where KiCad ignores it.
    pub radius_mm: f64,
}

impl CornerSmoothing {
    /// What a zone's copper settings say, or `None` when KiCad sent no mode
    /// (a KiCad older than 10.0.7).
    pub fn from_settings(copper: &board::CopperZoneSettings) -> Option<Self> {
        let mode = match board::ZoneCornerSmoothingMode::try_from(copper.corner_smoothing) {
            Ok(board::ZoneCornerSmoothingMode::ZcsmNone) => CornerMode::None,
            Ok(board::ZoneCornerSmoothingMode::ZcsmChamfer) => CornerMode::Chamfer,
            Ok(board::ZoneCornerSmoothingMode::ZcsmFillet) => CornerMode::Fillet,
            _ => return None,
        };
        let radius_mm = match mode {
            CornerMode::None => 0.0,
            _ => copper
                .corner_radius
                .as_ref()
                .map(|radius| nm_to_mm(radius.value_nm))
                .unwrap_or(0.0),
        };
        Some(CornerSmoothing { mode, radius_mm })
    }

    /// Write this smoothing into a zone's copper settings.
    pub fn apply(self, copper: &mut board::CopperZoneSettings) {
        let (mode, radius) = match self.mode {
            CornerMode::None => (board::ZoneCornerSmoothingMode::ZcsmNone, None),
            CornerMode::Chamfer => (
                board::ZoneCornerSmoothingMode::ZcsmChamfer,
                Some(distance(self.radius_mm)),
            ),
            CornerMode::Fillet => (
                board::ZoneCornerSmoothingMode::ZcsmFillet,
                Some(distance(self.radius_mm)),
            ),
        };
        copper.corner_smoothing = mode as i32;
        copper.corner_radius = radius;
    }

    /// The smoothing an edit asks for, given what the zone has now.
    ///
    /// A mode without a radius keeps the zone's radius; a radius without a
    /// mode keeps the zone's mode. Either is refused when what is kept does
    /// not make a complete setting: a chamfer or fillet of no size, or a size
    /// for corners that are not smoothed.
    pub fn merged(
        current: Option<Self>,
        mode: Option<CornerMode>,
        radius_mm: Option<f64>,
    ) -> Result<Self, String> {
        let mode = mode
            .or(current.map(|current| current.mode))
            .unwrap_or(CornerMode::None);
        if mode == CornerMode::None {
            return match radius_mm {
                Some(_) => Err(
                    "corner_radius needs corner_smoothing 'chamfer' or 'fillet': this zone's \
                     corners are not smoothed"
                        .to_string(),
                ),
                None => Ok(CornerSmoothing {
                    mode,
                    radius_mm: 0.0,
                }),
            };
        }
        let radius_mm = radius_mm
            .or(current
                .filter(|current| current.mode != CornerMode::None)
                .map(|current| current.radius_mm))
            .filter(|radius| *radius > 0.0)
            .ok_or_else(|| {
                format!(
                    "corner_smoothing '{}' needs a corner_radius above zero",
                    mode.as_str()
                )
            })?;
        Ok(CornerSmoothing { mode, radius_mm })
    }

    /// Whether `observed` is this setting, to within a nanometre.
    pub fn matches(self, observed: Option<Self>) -> bool {
        observed.is_some_and(|observed| {
            observed.mode == self.mode
                && (self.mode == CornerMode::None
                    || (observed.radius_mm - self.radius_mm).abs() < 1e-6)
        })
    }
}

/// A solder-mask opening over copper: the copper is left bare, as on a
/// current-carrying trace to be tinned, a test point or an RF feature.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SolderMaskOpening {
    /// How far the opening extends beyond the copper, in mm; negative makes
    /// it smaller. `None` takes the board's solder-mask expansion.
    pub margin_mm: Option<f64>,
}

impl SolderMaskOpening {
    /// The message KiCad takes for this opening.
    pub fn to_overrides(self) -> board::SolderMaskOverrides {
        board::SolderMaskOverrides {
            solder_mask_margin: self.margin_mm.map(distance),
            expose_copper: true,
        }
    }
}

/// A solder-mask opening as KiCad reported it on an item.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct IpcSolderMask {
    /// The copper is exposed through the mask.
    pub expose_copper: bool,
    /// The opening's own margin in mm; `None` when it follows the board's.
    pub margin_mm: Option<f64>,
}

impl IpcSolderMask {
    /// What an item's overrides say. `None` when the item has no opening:
    /// KiCad sends no overrides for copper that stays under the mask.
    pub fn from_overrides(overrides: Option<&board::SolderMaskOverrides>) -> Option<Self> {
        let overrides = overrides.filter(|overrides| overrides.expose_copper)?;
        Some(IpcSolderMask {
            expose_copper: true,
            margin_mm: overrides
                .solder_mask_margin
                .as_ref()
                .map(|margin| nm_to_mm(margin.value_nm)),
        })
    }

    /// Whether this is the opening that was asked for.
    pub fn matches(&self, requested: SolderMaskOpening) -> bool {
        self.expose_copper
            && match (requested.margin_mm, self.margin_mm) {
                (Some(wanted), Some(observed)) => (wanted - observed).abs() < 1e-6,
                (None, None) => true,
                _ => false,
            }
    }
}

/// Whether KiCad puts a solder-mask opening over copper on this layer. Only
/// the outer copper layers have a mask; KiCad accepts the setting on any
/// other layer, reports it back, and does not save it.
pub fn layer_has_solder_mask(layer: &str) -> bool {
    matches!(layer, "F.Cu" | "B.Cu")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fillet(radius_mm: f64) -> CornerSmoothing {
        CornerSmoothing {
            mode: CornerMode::Fillet,
            radius_mm,
        }
    }

    #[test]
    fn smoothing_round_trips_through_the_copper_settings() {
        let mut copper = board::CopperZoneSettings::default();
        assert_eq!(
            CornerSmoothing::from_settings(&copper),
            None,
            "an older KiCad sends no mode"
        );
        fillet(1.5).apply(&mut copper);
        assert_eq!(
            copper.corner_smoothing,
            board::ZoneCornerSmoothingMode::ZcsmFillet as i32
        );
        assert_eq!(copper.corner_radius.unwrap().value_nm, 1_500_000);
        assert_eq!(CornerSmoothing::from_settings(&copper), Some(fillet(1.5)));

        CornerSmoothing {
            mode: CornerMode::None,
            radius_mm: 0.0,
        }
        .apply(&mut copper);
        assert_eq!(copper.corner_radius, None);
        assert_eq!(
            CornerSmoothing::from_settings(&copper).map(|c| c.mode),
            Some(CornerMode::None)
        );
    }

    #[test]
    fn an_edit_keeps_what_it_does_not_name() {
        assert_eq!(
            CornerSmoothing::merged(Some(fillet(1.0)), Some(CornerMode::Chamfer), None),
            Ok(CornerSmoothing {
                mode: CornerMode::Chamfer,
                radius_mm: 1.0
            })
        );
        assert_eq!(
            CornerSmoothing::merged(Some(fillet(1.0)), None, Some(2.0)),
            Ok(fillet(2.0))
        );
        assert!(CornerSmoothing::merged(None, Some(CornerMode::Fillet), None).is_err());
        assert!(CornerSmoothing::merged(None, None, Some(1.0)).is_err());
        assert!(
            CornerSmoothing::merged(Some(fillet(1.0)), Some(CornerMode::None), Some(1.0)).is_err()
        );
        assert_eq!(
            CornerSmoothing::merged(Some(fillet(1.0)), Some(CornerMode::None), None)
                .map(|c| c.mode),
            Ok(CornerMode::None)
        );
    }

    #[test]
    fn a_mask_opening_is_reported_only_for_exposed_copper() {
        assert_eq!(IpcSolderMask::from_overrides(None), None);
        let covered = board::SolderMaskOverrides {
            solder_mask_margin: Some(distance(0.2)),
            expose_copper: false,
        };
        assert_eq!(IpcSolderMask::from_overrides(Some(&covered)), None);
        let opening = SolderMaskOpening {
            margin_mm: Some(0.1),
        };
        let read = IpcSolderMask::from_overrides(Some(&opening.to_overrides())).unwrap();
        assert!(read.matches(opening));
        assert!(!read.matches(SolderMaskOpening::default()));
        assert!(layer_has_solder_mask("B.Cu"));
        assert!(!layer_has_solder_mask("In1.Cu"));
        assert!(!layer_has_solder_mask("F.SilkS"));
    }
}
