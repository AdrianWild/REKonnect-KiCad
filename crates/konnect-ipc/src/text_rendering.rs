//! KiCad's own text measurement and rendering: `GetTextExtents` and
//! `GetTextAsShapes`.
//!
//! Both commands take a temporary text item, not one on a board, so neither
//! needs a document and neither changes anything. They answer with what KiCad
//! itself would draw, which is the only reliable size for a string: the width
//! of a glyph depends on the font, and an estimate from the character count is
//! wrong for any proportional font.

use super::{unpack_required, KiCadIpcClient};
use crate::gen::kiapi;
use anyhow::Result;

impl KiCadIpcClient {
    /// The bounding box KiCad computes for a text item, in board coordinates.
    pub fn get_text_extents(
        &self,
        text: kiapi::common::types::Text,
    ) -> Result<kiapi::common::types::Box2> {
        let command = kiapi::common::commands::GetTextExtents { text: Some(text) };
        unpack_required::<kiapi::common::types::Box2>(
            self.send_command(&command, "kiapi.common.commands.GetTextExtents")?,
            "GetTextExtents",
        )
    }

    /// The strokes or polygons KiCad draws for each text or text box given,
    /// in the order given.
    pub fn get_text_as_shapes(
        &self,
        texts: Vec<kiapi::common::commands::TextOrTextBox>,
    ) -> Result<Vec<kiapi::common::commands::TextWithShapes>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let command = kiapi::common::commands::GetTextAsShapes { text: texts };
        let response = unpack_required::<kiapi::common::commands::GetTextAsShapesResponse>(
            self.send_command(&command, "kiapi.common.commands.GetTextAsShapes")?,
            "GetTextAsShapes",
        )?;
        Ok(response.text_with_shapes)
    }
}
