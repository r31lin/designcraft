//! The images inside a placed PDF (or Illustrator file), shrunk for an export that downsamples or
//! compresses its images: catalogues place hundreds of `.ai` drawings whose photos are kept at
//! print size and placed small, and krilla embeds a placed page as it is. Each image the export
//! may shrink is rewritten in an incremental update of the placed file, so everything else in it
//! (vectors, inks, layers) stays byte for byte.

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

use craft_pdf::syntax::Filter;
use craft_pdf::syntax::Pdf;
use craft_pdf::syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};

use crate::PdfError;
use crate::optional_content::{append_with, edited_with};

/// JPEG quality for images written with Compress Images.
const JPEG_QUALITY: u8 = 85;

fn damaged() -> PdfError {
    PdfError::Write("the placed PDF's cross-reference table is damaged".into())
}

/// `bytes` with the images of the placed file shrunk, or `None` when nothing changes. `longest`
/// is the longest side the placed page is drawn at, in points: no image on it is drawn larger, so
/// pixels beyond `ppi` over that length are never seen. With `jpeg`, grey and RGB images (not
/// soft masks) become JPEGs.
pub(crate) fn shrink(bytes: &Arc<Vec<u8>>, longest: f64, ppi: Option<f64>, jpeg: bool) -> Option<Arc<Vec<u8>>> {
    if ppi.is_none() && !jpeg {
        return None;
    }
    let pdf = Pdf::new(bytes.clone()).ok()?;
    let streams: Vec<Stream<'_>> = pdf
        .objects()
        .into_iter()
        .filter_map(|o| match o {
            Object::Stream(s) if s.dict().get::<Name<'_>>(b"Subtype").is_some_and(|n| n.as_ref() == b"Image") => Some(s),
            _ => None,
        })
        .collect();
    let masks: HashSet<ObjectIdentifier> = streams.iter().filter_map(|s| s.dict().get_ref(b"SMask")).map(Into::into).collect();
    // A mask with a matte colour must keep its image's size: both stay as they are.
    let matted: HashSet<ObjectIdentifier> = streams
        .iter()
        .filter(|s| s.dict().get::<Stream<'_>>(b"SMask").is_some_and(|m| m.dict().contains_key(b"Matte")))
        .map(Stream::obj_id)
        .collect();
    let limit = ppi.map(|ppi| longest.max(0.0) / 72.0 * ppi);
    let changes: Vec<(ObjectIdentifier, Vec<u8>)> = streams
        .iter()
        .filter(|s| !matted.contains(&s.obj_id()) && !s.dict().contains_key(b"Matte"))
        .filter_map(|s| Some((s.obj_id(), shrunk(s, limit, jpeg && !masks.contains(&s.obj_id()))?)))
        .collect();
    if changes.is_empty() {
        return None;
    }
    append_with(bytes, &changes, None, damaged, damaged).ok().map(Arc::new)
}

/// Pixels kept along a side of `n` pixels drawn at most `limit` pixels' worth: resampled only when
/// it has more than 1.5 × that (as placed images are).
fn kept(n: u32, limit: Option<f64>) -> u32 {
    match limit {
        Some(l) if f64::from(n) > 1.5 * l => (l.ceil() as u32).clamp(1, n),
        _ => n,
    }
}

/// The colour components of an image's colour space; `None` for one this doesn't resample
/// (indexed, pattern, unknown).
fn components(dict: &Dict<'_>) -> Option<usize> {
    let by_name = |n: &[u8]| match n {
        b"DeviceGray" | b"G" | b"CalGray" | b"Separation" => Some(1),
        b"DeviceRGB" | b"RGB" | b"CalRGB" | b"Lab" => Some(3),
        b"DeviceCMYK" | b"CMYK" => Some(4),
        _ => None,
    };
    if let Some(n) = dict.get::<Name<'_>>(b"ColorSpace") {
        return by_name(n.as_ref());
    }
    let cs = dict.get::<Array<'_>>(b"ColorSpace")?;
    let mut it = cs.iter::<Object<'_>>();
    let Some(Object::Name(family)) = it.next() else { return None };
    match family.as_ref() {
        b"DeviceN" => match it.next()? {
            Object::Array(names) => Some(names.raw_iter().count()).filter(|n| *n > 0),
            _ => None,
        },
        b"ICCBased" => match it.next()? {
            Object::Stream(icc) => icc.dict().get::<usize>(b"N").filter(|n| matches!(n, 1 | 3 | 4)),
            _ => None,
        },
        other => by_name(other),
    }
}

/// The image stream `s` rewritten (dictionary and data) when it is resampled or recompressed.
fn shrunk(s: &Stream<'_>, limit: Option<f64>, jpeg: bool) -> Option<Vec<u8>> {
    let d = s.dict();
    if d.get::<bool>(b"ImageMask").unwrap_or(false)
        || d.get::<u8>(b"BitsPerComponent") != Some(8)
        || d.get::<Array<'_>>(b"Mask").is_some()
        || d.contains_key(b"SMaskInData")
    {
        return None;
    }
    // Only losslessly coded images: a JPEG (or JPX, JBIG2, fax) keeps its own coding.
    let filters = s.filters();
    if !filters
        .iter()
        .all(|f| matches!(f, Filter::FlateDecode | Filter::LzwDecode | Filter::RunLengthDecode | Filter::AsciiHexDecode | Filter::Ascii85Decode))
    {
        return None;
    }
    let comps = components(d)?;
    let (w, h) = (d.get::<u32>(b"Width")?, d.get::<u32>(b"Height")?);
    let (tw, th) = (kept(w, limit), kept(h, limit));
    let jpeg = jpeg && matches!(comps, 1 | 3);
    if (tw, th) == (w, h) && !jpeg {
        return None;
    }
    let data = s.decoded().ok()?;
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(comps)?;
    if data.len() < len {
        return None;
    }
    let pixels = if (tw, th) == (w, h) { data[..len].to_vec() } else { box_resample(&data[..len], (w, h), comps, (tw, th)) };
    let (filter, encoded) = if jpeg {
        // Samples as they are (a spot's tints, Lab values…): a JPEG stores what it is given.
        let layout = if comps == 1 { craft_image_codecs::ChannelLayout::Gray } else { craft_image_codecs::ChannelLayout::Rgb };
        let img = craft_image_codecs::Image::from_raw(tw, th, layout, craft_image_codecs::SampleType::U8, pixels).ok()?;
        let options = craft_image_codecs::EncodeOptions { jpeg_quality: JPEG_QUALITY, ..Default::default() };
        (b"/DCTDecode".as_slice(), craft_image_codecs::encode(&img, craft_image_codecs::Format::Jpeg, &options).ok()?)
    } else {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&pixels).ok()?;
        (b"/FlateDecode".as_slice(), z.finish().ok()?)
    };
    // Smaller or not at all: a JPEG of a flat drawing can come out larger than its Flate.
    if (tw, th) == (w, h) && encoded.len() >= s.raw_data().len() {
        return None;
    }
    let (ws, hs, ls) = (tw.to_string(), th.to_string(), encoded.len().to_string());
    let replacements: [(&[u8], &[u8]); 6] = [
        (b"Width", ws.as_bytes()),
        (b"Height", hs.as_bytes()),
        (b"Filter", filter),
        (b"DecodeParms", b""),
        (b"Length", ls.as_bytes()),
        (b"BitsPerComponent", b"8"),
    ];
    let mut body = edited_with(d, &replacements, damaged).ok()?;
    body.extend_from_slice(b"\nstream\n");
    body.extend_from_slice(&encoded);
    body.extend_from_slice(b"\nendstream");
    Some(body)
}

/// Area-average resampling of interleaved 8-bit samples, `comps` per pixel.
fn box_resample(src: &[u8], (w, h): (u32, u32), comps: usize, (tw, th): (u32, u32)) -> Vec<u8> {
    let (w, h, tw, th) = (w as usize, h as usize, tw as usize, th as usize);
    let span = |i: usize, n: usize, t: usize| (i * n / t, ((i + 1) * n / t).max(i * n / t + 1).min(n));
    let mut out = Vec::with_capacity(tw * th * comps);
    let mut acc = vec![0u64; comps];
    for ty in 0..th {
        let (y0, y1) = span(ty, h, th);
        for tx in 0..tw {
            let (x0, x1) = span(tx, w, tw);
            acc.iter_mut().for_each(|a| *a = 0);
            for y in y0..y1 {
                let row = &src[(y * w + x0) * comps..(y * w + x1) * comps];
                for px in row.chunks_exact(comps) {
                    for (a, v) in acc.iter_mut().zip(px) {
                        *a += u64::from(*v);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            out.extend(acc.iter().map(|a| ((a + n / 2) / n) as u8));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-page PDF with a `w`×`h` Separation image (Flate), as Illustrator writes photos.
    fn pdf_with_image(w: u32, h: u32) -> Vec<u8> {
        let pixels: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&pixels).unwrap();
        let data = z.finish().unwrap();
        let content = b"q 100 0 0 100 0 0 cm /Im0 Do Q";
        let objs: Vec<Vec<u8>> = vec![
            b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
            b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
            b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Resources<</XObject<</Im0 5 0 R>>>>/Contents 4 0 R>>".to_vec(),
            [format!("<</Length {}>>\nstream\n", content.len()).into_bytes(), content.to_vec(), b"\nendstream".to_vec()].concat(),
            [
                format!(
                    "<</Type/XObject/Subtype/Image/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace[/Separation/Gold/DeviceCMYK<</FunctionType 2/Domain[0 1]/C0[0 0 0 0]/C1[0 0.3 1 0]/N 1>>]/Filter/FlateDecode/Length {}>>\nstream\n",
                    data.len()
                )
                .into_bytes(),
                data,
                b"\nendstream".to_vec(),
            ]
            .concat(),
        ];
        let mut out = b"%PDF-1.6\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(o);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f\r\n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n\r\n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
    }

    fn image(bytes: &[u8]) -> (u32, u32, String, Vec<u8>) {
        let pdf = Pdf::new(Arc::new(bytes.to_vec())).unwrap();
        let s = pdf
            .objects()
            .into_iter()
            .find_map(|o| match o {
                Object::Stream(s) if s.dict().get::<Name<'_>>(b"Subtype").is_some_and(|n| n.as_ref() == b"Image") => Some(s),
                _ => None,
            })
            .unwrap();
        let d = s.dict();
        let filter = d.get::<Name<'_>>(b"Filter").map(|n| String::from_utf8_lossy(n.as_ref()).into_owned()).unwrap_or_default();
        let cs = d.get::<Array<'_>>(b"ColorSpace").and_then(|a| a.iter::<Name<'_>>().next()).map(|n| n.as_ref().to_vec()).unwrap_or_default();
        (d.get::<u32>(b"Width").unwrap(), d.get::<u32>(b"Height").unwrap(), filter, cs)
    }

    /// A 1000-pixel image on a page drawn 72 pt wide is resampled to 150 ppi there, keeps its
    /// spot colour space, and becomes a grey JPEG with compression.
    #[test]
    fn a_placed_spot_image_is_resampled_to_the_ppi_it_is_drawn_at() {
        let bytes = Arc::new(pdf_with_image(1000, 500));
        let out = shrink(&bytes, 72.0, Some(150.0), false).unwrap();
        assert_eq!(image(&out), (150, 150, "FlateDecode".into(), b"Separation".to_vec()));
        let out = shrink(&bytes, 72.0, Some(150.0), true).unwrap();
        assert_eq!(image(&out).2, "DCTDecode");
        // The update is appended: the file grows, but the page now draws the small image.
        // Drawn large enough for its pixels: nothing to do without compression.
        assert!(shrink(&bytes, 720.0, Some(150.0), false).is_none());
        assert!(shrink(&bytes, 72.0, None, false).is_none());
    }

    #[test]
    fn box_resampling_averages_each_block() {
        let src = [0, 10, 20, 30, 100, 110, 120, 130];
        assert_eq!(box_resample(&src, (4, 2), 1, (2, 1)), [55, 75]);
        assert_eq!(box_resample(&[1, 2, 3, 5, 6, 7], (2, 1), 3, (1, 1)), [3, 4, 5]);
    }
}
