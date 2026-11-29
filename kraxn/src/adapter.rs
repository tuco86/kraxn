//! Turns kraxn's image records into what one viewer's terminal understands.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;

use crate::encode::{ImageForm, Target};
use crate::image::{self, ImageHash, Pixels};
use crate::native::{Parser, Piece, Placed, Record};

/// Placements whose kitty ids an adapter remembers for their deletes; older
/// ones are forgotten.
const REMEMBERED: usize = 4096;

/// One viewer's view of a session's bytes: live output, restores and pages
/// all carry kraxn's image records, and the adapter of the viewer's
/// [`Target`] turns them into its form. It keeps state across calls, such as
/// the images its terminal holds, so a viewer gets one adapter for the whole
/// time it is attached and every byte for it goes through it.
#[derive(Debug)]
pub struct Adapter {
    form: ImageForm,
    parser: Parser,
    kitty: Kitty,
}

impl Adapter {
    pub fn new(target: &Target) -> Adapter {
        Adapter {
            form: target.images,
            parser: Parser::default(),
            kitty: Kitty::default(),
        }
    }

    /// Appends `bytes` in the viewer's form to `out`.
    pub fn adapt(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        let kitty = &mut self.kitty;
        match self.form {
            ImageForm::Native => out.extend_from_slice(bytes),
            ImageForm::None => self.parser.feed(bytes, &mut |piece| {
                if let Piece::Bytes(b) = piece {
                    out.extend_from_slice(b);
                }
            }),
            ImageForm::Kitty => self.parser.feed(bytes, &mut |piece| match piece {
                Piece::Bytes(b) => {
                    // A reset clears the terminal's images.
                    if b.windows(2).any(|w| w == b"\x1bc") {
                        *kitty = Kitty::default();
                    }
                    out.extend_from_slice(b);
                }
                Piece::Record(record) => kitty.record(record, out),
            }),
        }
    }
}

/// The kitty ids a terminal holds: one image id per image, one placement id
/// per placed run of rows.
#[derive(Debug)]
struct Kitty {
    images: HashMap<ImageHash, u32>,
    next_image: u32,
    /// Placement to its image id and the placement ids of its runs.
    placements: BTreeMap<u64, (u32, Vec<u32>)>,
    next_placement: u32,
}

impl Default for Kitty {
    fn default() -> Kitty {
        Kitty {
            images: HashMap::new(),
            next_image: 1,
            placements: BTreeMap::new(),
            next_placement: 1,
        }
    }
}

impl Kitty {
    fn record(&mut self, record: Record, out: &mut Vec<u8>) {
        match record {
            Record::Image { hash, webp } => {
                // Sending an image again would make the terminal drop its
                // placements.
                if self.images.contains_key(&hash) {
                    return;
                }
                let Some(pixels) = Pixels::from_webp(&webp) else {
                    return;
                };
                let id = self.next_image;
                self.next_image = self.next_image.checked_add(1).unwrap_or(1);
                self.images.insert(hash, id);
                transmit(id, &pixels, out);
            }
            Record::Place(p) => {
                // A kitty terminal keeps its layers apart from text.
                if p.at.is_some() {
                    return;
                }
                let Some(&image) = self.images.get(&p.image) else {
                    return;
                };
                let id = self.next_placement;
                self.next_placement = self.next_placement.checked_add(1).unwrap_or(1);
                placement(image, id, &p, out);
                self.placements
                    .entry(p.placement)
                    .or_insert_with(|| (image, Vec::new()))
                    .1
                    .push(id);
                if self.placements.len() > REMEMBERED {
                    self.placements.pop_first();
                }
            }
            Record::Delete { placement } => {
                if let Some((image, ids)) = self.placements.remove(&placement) {
                    for id in ids {
                        let _ = write!(out, "\x1b_Ga=d,d=i,i={image},p={id},q=2\x1b\\");
                    }
                }
            }
        }
    }
}

/// A direct kitty transfer of `pixels` as image `id`: deflated RGBA in
/// base64, in chunks of 4096 bytes.
fn transmit(id: u32, pixels: &Pixels, out: &mut Vec<u8>) {
    let data = image::base64_encode(&image::deflate(&pixels.rgba));
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    for (k, chunk) in chunks.iter().enumerate() {
        let more = (k + 1 < chunks.len()) as u8;
        let _ = if k == 0 {
            write!(
                out,
                "\x1b_Ga=t,t=d,f=32,o=z,s={},v={},i={id},q=2,m={more};",
                pixels.width, pixels.height
            )
        } else {
            write!(out, "\x1b_Gm={more},q=2;")
        };
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
}

/// A kitty placement of the rows a record shows, at the cursor, which stays.
fn placement(image: u32, id: u32, p: &Placed, out: &mut Vec<u8>) {
    let [x, y, w, h] = p.shown_source();
    let _ = write!(
        out,
        "\x1b_Ga=p,i={image},p={id},x={x},y={y},w={w},h={h},c={},r={},z={},C=1,q=2\x1b\\",
        p.cols, p.count, p.z
    );
}
