use crate::properties::{PropertyDeclaration, shorthands::background::LonghandsToSerialize};
use std::fmt::{self, Write};
use style_traits::{CssWriter, values::SequenceWriter};

/// CSSOM includes every component of the coordinated layers, with the
/// resolved color first on the final layer only.
pub(super) fn serialize(declarations: &[PropertyDeclaration], text: &mut String) -> fmt::Result {
    let bg = LonghandsToSerialize::from_iter(declarations.iter()).map_err(|()| fmt::Error)?;
    let images = &bg.background_image.0;
    let mut out = CssWriter::new(text);
    for (i, image) in images.iter().enumerate() {
        if i != 0 {
            out.write_str(", ")?;
        }
        let mut layer = SequenceWriter::new(&mut out, " ");
        if i + 1 == images.len() {
            layer.item(bg.background_color)?;
        }
        layer.item(image)?;
        layer.item(&bg.background_repeat.0[i])?;
        layer.item(&bg.background_attachment.0[i])?;
        layer.item(&bg.background_position_x.0[i])?;
        layer.item(&bg.background_position_y.0[i])?;
        layer.raw_item("/")?;
        layer.item(&bg.background_size.0[i])?;
        layer.item(&bg.background_origin.0[i])?;
        layer.item(&bg.background_clip.0[i])?;
    }
    Ok(())
}
