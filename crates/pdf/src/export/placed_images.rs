//! The images inside a placed PDF (or Illustrator file), shrunk by Export PDF › Compression:
//! catalogues place hundreds of `.ai` drawings whose photos are kept at print size and placed
//! small, and krilla embeds a placed page as it is. Each image the settings would downsample or
//! JPEG-encode is rewritten in an incremental update of the placed file, so everything else in it
//! (vectors, inks, layers) stays byte for byte.

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

use craft_pdf::syntax::Filter;
use craft_pdf::syntax::Pdf;
use craft_pdf::syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};

use super::images::{Class, Compression};
use crate::PdfError;
use crate::optional_content::{append_with, edited_with};

fn damaged() -> PdfError {
    PdfError::Write("the placed PDF's cross-reference table is damaged".into())
}

/// `settings` with every class that downsamples doing it by area average, the resampling this
/// module does: it needs no scratch buffer, so no image is left at its size for memory.
pub(super) fn averaged(settings: &crate::CompressionSettings) -> crate::CompressionSettings {
    let mut s = settings.clone();
    for d in [&mut s.color.downsample, &mut s.gray.downsample, &mut s.mono.downsample] {
        if *d != crate::Downsample::None {
            *d = crate::Downsample::Average;
        }
    }
    s
}

/// `bytes` with the images of the placed file shrunk as `compression` says, or `None` when
/// nothing changes. `longest` is the longest side the placed page is drawn at, in points (`None`:
/// not measured, so nothing is downsampled): no image on it is drawn larger, so pixels beyond a
/// class's resolution over that length are never seen. Grey and RGB images (not soft masks)
/// become JPEGs when their class's codec says so.
pub(super) fn shrink(bytes: &Arc<Vec<u8>>, longest: Option<f64>, compression: &Compression<'_>) -> Option<Arc<Vec<u8>>> {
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
    let changes: Vec<(ObjectIdentifier, Vec<u8>)> = streams
        .iter()
        .filter(|s| !matted.contains(&s.obj_id()) && !s.dict().contains_key(b"Matte"))
        .filter_map(|s| Some((s.obj_id(), shrunk(s, longest, compression, !masks.contains(&s.obj_id()))?)))
        .collect();
    if changes.is_empty() {
        return None;
    }
    append_with(bytes, &changes, None, damaged, damaged).ok().map(Arc::new)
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
/// `may_jpeg`: not a soft mask.
fn shrunk(s: &Stream<'_>, longest: Option<f64>, compression: &Compression<'_>, may_jpeg: bool) -> Option<Vec<u8>> {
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
    if w == 0 || h == 0 {
        return None;
    }
    // The plan measures an image's width against its placed width: the longer side of the image
    // goes against the page's longest side.
    let placed = longest.map(|l| l * f64::from(w) / f64::from(w.max(h)));
    let class = if comps == 1 { Class::Gray } else { Class::Color };
    let plan = Compression {
        settings: compression.settings,
        legacy_jpeg: compression.legacy_jpeg,
        placed,
        to_cmyk: None,
        rgb_only: false,
        unconverted: Default::default(),
        downsample_skipped: Default::default(),
    }
    .plan(class, (w, h), false);
    let (tw, th) = plan.size.unwrap_or((w, h));
    let quality = plan.quality.filter(|_| may_jpeg && matches!(comps, 1 | 3));
    if (tw, th) == (w, h) && quality.is_none() {
        return None;
    }
    let data = s.decoded().ok()?;
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(comps)?;
    if data.len() < len {
        return None;
    }
    let pixels = if (tw, th) == (w, h) { data[..len].to_vec() } else { box_resample(&data[..len], (w, h), comps, (tw, th)) };
    let (filter, encoded) = if let Some(quality) = quality {
        // Samples as they are (a spot's tints, Lab values…): a JPEG stores what it is given.
        let layout = if comps == 1 { craft_image_codecs::ChannelLayout::Gray } else { craft_image_codecs::ChannelLayout::Rgb };
        let img = craft_image_codecs::Image::from_raw(tw, th, layout, craft_image_codecs::SampleType::U8, pixels).ok()?;
        let options = craft_image_codecs::EncodeOptions { jpeg_quality: quality, ..Default::default() };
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

    fn compression(settings: &crate::CompressionSettings) -> Compression<'_> {
        Compression {
            settings,
            legacy_jpeg: false,
            placed: None,
            to_cmyk: None,
            rgb_only: false,
            unconverted: Default::default(),
            downsample_skipped: Default::default(),
        }
    }

    /// Grey: downsampled above 150 ppi to 150 ppi, with the codec `codec`.
    fn grey(codec: crate::ImageCodec) -> crate::CompressionSettings {
        let gray = crate::ImageCompression {
            downsample: crate::Downsample::Bicubic,
            ppi: 150.0,
            above_ppi: 150.0,
            compression: codec,
            ..Default::default()
        };
        averaged(&crate::CompressionSettings { gray, ..Default::default() })
    }

    /// A 1000-pixel image on a page drawn 72 pt wide is resampled to the grey class's 150 ppi
    /// there, keeps its spot colour space, and becomes a grey JPEG when the codec says so.
    #[test]
    fn a_placed_spot_image_is_resampled_to_the_ppi_it_is_drawn_at() {
        let bytes = Arc::new(pdf_with_image(1000, 500));
        let zip = grey(crate::ImageCodec::Zip);
        let out = shrink(&bytes, Some(72.0), &compression(&zip)).unwrap();
        assert_eq!(image(&out), (150, 75, "FlateDecode".into(), b"Separation".to_vec()));
        let jpeg = grey(crate::ImageCodec::Jpeg);
        let out = shrink(&bytes, Some(72.0), &compression(&jpeg)).unwrap();
        assert_eq!(image(&out).2, "DCTDecode");
        // Drawn large enough for its pixels, or not measured: nothing to do without JPEG.
        assert!(shrink(&bytes, Some(720.0), &compression(&zip)).is_none());
        assert!(shrink(&bytes, None, &compression(&zip)).is_none());
        // Compression left as it is changes nothing.
        let unchanged = crate::CompressionSettings::default();
        assert!(shrink(&bytes, Some(72.0), &compression(&unchanged)).is_none());
    }

    /// The widths of the images an export wrote (the export embeds the placed page with its own).
    fn exported_widths(d: &designcraft_doc::Document, compression: crate::CompressionSettings) -> Vec<u32> {
        let opts = crate::PdfOptions { compression, ..Default::default() };
        let r = crate::export_pdf_with_report(d, &designcraft_compose::Cache::new(), &opts).unwrap();
        let pdf = Pdf::new(Arc::new(r.bytes)).unwrap();
        let mut out: Vec<u32> = pdf
            .objects()
            .into_iter()
            .filter_map(|o| match o {
                Object::Stream(s) if s.dict().get::<Name<'_>>(b"Subtype").is_some_and(|n| n.as_ref() == b"Image") => s.dict().get::<u32>(b"Width"),
                _ => None,
            })
            .collect();
        out.sort_unstable();
        out
    }

    /// A placed PDF's page drawn 72 pt wide: Compression downsamples the 1000-pixel photo inside
    /// it as it would a placed raster that size, and leaves it alone when it is off.
    #[test]
    fn an_export_downsamples_the_images_inside_a_placed_pdf() {
        use designcraft_doc::{Asset, AssetId, Content, Fitting, Graphic, Item, ItemId, Shape, SpreadRef};
        let mut d = designcraft_doc::Document::new(&designcraft_doc::build::NewDocument::default());
        let asset = AssetId(d.alloc());
        let data = pdf_with_image(1000, 500);
        d.assets.insert(
            asset,
            Arc::new(Asset { id: asset, name: "photo.ai".into(), mime: "application/pdf".into(), data: data.into(), ..Default::default() }),
        );
        let lid = d.default_layer();
        let r = designcraft_geom::Rect::new(72.0, 72.0, 144.0, 144.0);
        let mut it = Item::new(ItemId(d.alloc()), lid, Shape::Rectangle, designcraft_geom::shapes::rectangle(r));
        it.content = Content::Graphic(Graphic {
            layer_options: None,
            asset,
            size: (100.0, 100.0),
            xf: designcraft_geom::Affine::translate((72.0, 72.0)) * designcraft_geom::Affine::scale(0.72),
            clip: None,
            auto_fit: Fitting::FillProportionally,
            fit_align: 4,
            crop: [0.0; 4],
            wrap: Default::default(),
            fill: Default::default(),
        });
        d.insert_item(SpreadRef::Doc(0), it, None).unwrap();
        assert_eq!(exported_widths(&d, crate::CompressionSettings::default()), [1000]);
        assert_eq!(exported_widths(&d, grey(crate::ImageCodec::Zip)), [150]);
    }

    #[test]
    fn box_resampling_averages_each_block() {
        let src = [0, 10, 20, 30, 100, 110, 120, 130];
        assert_eq!(box_resample(&src, (4, 2), 1, (2, 1)), [55, 75]);
        assert_eq!(box_resample(&[1, 2, 3, 5, 6, 7], (2, 1), 3, (1, 1)), [3, 4, 5]);
    }
}
