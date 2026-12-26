use crate::core::{
    Artifact, ArtifactMetadata, CropRegion, Fit, MAX_DECODED_PIXELS, MAX_OUTPUT_PIXELS, MediaType,
    MetadataKind, MetadataPolicy, NormalizedTransformOptions, NormalizedTransformRequest,
    OptimizeMode, Position, QualityMetric, Rotation, TargetQuality, TransformError,
    TransformRequest, TransformResult, TransformWarning, WatermarkInput,
    default_lossy_target_quality,
};
use crate::{RawArtifact, Rgba8, sniff_artifact};
use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::JpegDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{
    CompressionType as PngCompressionType, FilterType as PngFilterType, PngDecoder, PngEncoder,
};
use image::codecs::tiff::TiffDecoder;
use image::codecs::webp::WebPDecoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::metadata::Orientation;
use image::{
    ColorType, DynamicImage, GenericImageView, ImageBuffer, ImageDecoder, ImageEncoder,
    ImageFormat, Pixel, Rgba, RgbaImage,
};
use std::io::Cursor;
use std::time::{Duration, Instant};

/// Transforms a raster artifact using the current backend implementation.
///
/// The input artifact must already be classified by [`crate::sniff_artifact`]. This backend
/// performs raster-only work for the current implementation phase: optional EXIF auto-orient
/// for JPEG input, explicit rotation, resize handling, and encoding into the requested output
/// format. Metadata stripping remains the default, while `preserve_exif` retains EXIF and
/// `keep-metadata` retains EXIF plus ICC profiles for JPEG, PNG, and WebP output. XMP is carried
/// for JPEG, PNG, and WebP; IPTC only for JPEG. Metadata the target format cannot round-trip is
/// silently dropped and reported as [`TransformWarning::MetadataDropped`] warnings in the
/// returned [`TransformResult`].
///
/// # Errors
///
/// Returns [`TransformError::InvalidOptions`] when the request fails Core validation,
/// [`TransformError::DecodeFailed`] or [`TransformError::EncodeFailed`] when image processing
/// fails, and [`TransformError::CapabilityMissing`] for features that are intentionally not
/// implemented, such as a lossless JPEG optimization that would have to re-encode the pixels.
pub(crate) fn transform_raster(
    request: TransformRequest,
) -> Result<TransformResult, TransformError> {
    let normalized = request.normalize()?;
    // Validate containers before passthrough optimization and metadata reads;
    // both paths can open a decoder before decode_input is called.
    validate_container(&normalized.input)?;
    if let Some(result) = try_passthrough_lossless_optimization(&normalized)? {
        return Ok(result);
    }
    let budget = EncodeDeadline::starting(normalized.options.deadline);

    let (retained_metadata, mut warnings) = extract_retained_metadata(
        &normalized.input,
        normalized.options.metadata_policy,
        normalized.options.auto_orient,
        normalized.options.format,
    )?;

    check_input_pixel_limit(&normalized.input)?;

    let mut image = decode_input(&normalized.input)?;
    budget.check("decode")?;

    image = apply_pixel_stages(image, &normalized, budget, normalized.options.crop)?;

    // Formats without an alpha channel need the transparency resolved before the encoder
    // sees it, or it is truncated away rather than composited.
    image = flatten_for_opaque_output(
        image,
        normalized.options.background,
        normalized.options.format,
    );

    // Kept apart from `warnings` until the passthrough below has decided: a warning about
    // the encode is void when the encode is not what gets returned.
    let mut encode_warnings = Vec::new();
    let encoded = encode_output(
        &image,
        normalized.options.format,
        &normalized.options,
        retained_metadata.as_ref(),
        budget,
        &mut encode_warnings,
    )?;
    budget.check("encode")?;

    // Post-encode byte-level injection for metadata the encoders cannot embed themselves:
    // XMP/IPTC for JPEG and PNG, and the whole WebP metadata set for lossy output, which
    // libwebp writes without any container chunks.
    let bytes = if let Some(ref metadata) = retained_metadata {
        inject_metadata(
            encoded.bytes,
            normalized.options.format,
            metadata,
            encoded.used_lossy_webp,
            &mut warnings,
        )
    } else {
        encoded.bytes
    };

    // `auto` and `lossless` both mean "no bigger than what you were handed". The input's
    // own bytes are a candidate whenever no pixel transform was asked for, and for an image
    // the encoder compresses worse than whatever produced the input they are the smallest.
    let bytes = match smaller_passthrough(&normalized, &bytes) {
        Some(input) => input,
        None => {
            warnings.append(&mut encode_warnings);
            bytes
        }
    };

    let (width, height) = image.dimensions();
    // Read the tag back out of the encoded bytes rather than predicting it: with
    // auto-orientation off and metadata retained, the output carries the input's tag, and
    // this is what `inspect` reports for the same file. Asked of the output's own format,
    // because every container that can carry the tag can carry it into the output too.
    let orientation = crate::core::exif_orientation(normalized.options.format, &bytes);
    if let Some(warning) = dropped_orientation_warning(
        &normalized.input,
        normalized.options.auto_orient,
        orientation,
    ) {
        warnings.push(warning);
    }

    Ok(TransformResult {
        artifact: Artifact::new(
            bytes,
            normalized.options.format,
            ArtifactMetadata {
                width: Some(width),
                height: Some(height),
                frame_count: 1,
                duration: None,
                has_alpha: Some(output_has_alpha(&image, normalized.options.format)),
                orientation,
            },
        ),
        warnings,
    })
}

/// Runs the stages that touch pixels, in the order `docs/pipeline.md` fixes: auto-orient,
/// rotate, crop, resize, blur, sharpen, grayscale, watermark.
///
/// This is the only place that order is written down, and both codecs come through it. A
/// raster input arrives decoded; a drawing arrives rasterized, which is what the same
/// document means by a drawing joining the raster pipeline. While there is one copy, a stage
/// cannot be in one position for one kind of source and another position for the next.
///
/// The order is the contract, not the order the caller wrote the options in. Each stage
/// works on the one before it, and each checks the deadline after it, so a pipeline that has
/// spent its budget stops at the next boundary rather than carrying on. A stage already under
/// way is not interrupted, so the transform returns after the deadline by however long that
/// stage takes. The output pixel limit is checked before the resize rather than after, from
/// the dimensions alone, so an outsized request is refused without allocating the buffer it
/// asked for.
///
/// The rectangle the crop stage cuts is an argument rather than `normalized.options.crop`
/// because it is the one stage input that depends on how the buffer was produced. A raster
/// input passes the request's own rectangle, since it decodes at the source's own size. A
/// drawing passes the rectangle scaled into the space it was rasterized in, or none at all
/// when the region was rendered directly and there is nothing left to cut.
pub(crate) fn apply_pixel_stages(
    mut image: DynamicImage,
    normalized: &NormalizedTransformRequest,
    budget: EncodeDeadline,
    crop: Option<CropRegion>,
) -> Result<DynamicImage, TransformError> {
    let options = &normalized.options;

    if options.auto_orient {
        image = apply_auto_orientation(image, &normalized.input);
    }

    image = apply_rotation(image, options.rotate, options.background, options.format)?;
    budget.check("rotate")?;

    if let Some(crop) = crop {
        image = apply_crop(image, crop)?;
        budget.check("crop")?;
    }

    check_output_pixel_limit(
        &image,
        options.width,
        options.height,
        options.fit,
        options.without_enlargement,
        options.format,
    )?;
    image = apply_resize(
        image,
        options.width,
        options.height,
        options.fit,
        options.position,
        options.background,
        options.format,
        options.without_enlargement,
    );
    budget.check("resize")?;

    if let Some(sigma) = options.blur {
        image = blur_image(image, sigma);
        budget.check("blur")?;
    }

    if let Some(sigma) = options.sharpen {
        image = sharpen_image(image, sigma);
        budget.check("sharpen")?;
    }

    // Luminance uses the Rec. 601 weights, so an opaque input becomes `Luma8` and one with
    // alpha becomes `LumaA8`. The encoder layer widens either back to `Rgb8`/`Rgba8`, so no
    // stage after this one has to care which of the two came out.
    if options.grayscale {
        image = image.grayscale();
        budget.check("grayscale")?;
    }

    if let Some(ref watermark) = normalized.watermark {
        image = apply_watermark(image, watermark)?;
        budget.check("watermark")?;
    }

    Ok(image)
}

fn decode_input(input: &Artifact) -> Result<DynamicImage, TransformError> {
    let image_format = match input.media_type {
        MediaType::Jpeg => ImageFormat::Jpeg,
        MediaType::Png => ImageFormat::Png,
        MediaType::Webp => ImageFormat::WebP,
        MediaType::Bmp => ImageFormat::Bmp,
        MediaType::Tiff => ImageFormat::Tiff,
        MediaType::Gif => ImageFormat::Gif,
        MediaType::Svg => {
            return Err(TransformError::UnsupportedInputMediaType(
                "SVG input should be routed to transform_svg, not transform_raster".into(),
            ));
        }
    };

    contain_codec_panic(
        || {
            TransformError::DecodeFailed(format!(
                "{} image data is incomplete or corrupt",
                input.media_type.as_name()
            ))
        },
        || {
            let image = image::load_from_memory_with_format(&input.bytes, image_format)
                .map_err(|error| decode_failure(input.media_type, &error))?;
            // A GIF whose logical screen is 0x0 decodes to an empty canvas whatever its
            // frames hold. Nothing after this can make an image of it: a resize turned it
            // into a 1x1 output and a plain conversion failed in the encoder.
            if image.width() == 0 || image.height() == 0 {
                return Err(TransformError::DecodeFailed(format!(
                    "{} image has no pixels",
                    input.media_type.as_name()
                )));
            }
            Ok(image)
        },
    )
}

/// Rejects a container whose declared lengths a decoder trusts more than it should. Every
/// image is checked before it is decoded, the overlay of a watermark included.
fn validate_container(input: &Artifact) -> Result<(), TransformError> {
    match input.media_type {
        MediaType::Png => validate_png_palette(&input.bytes),
        MediaType::Webp => validate_webp_chunks(&input.bytes),
        _ => Ok(()),
    }
}

/// The WebP decoder may reserve memory from a chunk's declared size before
/// checking whether the payload exists. Walk the RIFF chunks before opening it.
fn validate_webp_chunks(bytes: &[u8]) -> Result<(), TransformError> {
    parse_webp_chunks(bytes).map(|_| ()).map_err(|_error| {
        TransformError::DecodeFailed("webp image data is incomplete or corrupt".into())
    })
}

/// Reject malformed PLTE lengths before the png decoder expands palette entries.
/// png 0.18.1 indexes the palette in triples and panics on a partial entry.
fn validate_png_palette(bytes: &[u8]) -> Result<(), TransformError> {
    let invalid = || TransformError::DecodeFailed("png image data is incomplete or corrupt".into());
    let mut offset = 8;
    while offset + 12 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|start| start.checked_add(length))
            .ok_or_else(invalid)?;
        if end > bytes.len() {
            return Err(invalid());
        }
        let kind = &bytes[offset + 4..offset + 8];
        if kind == b"PLTE" && (length == 0 || length > 768 || !length.is_multiple_of(3)) {
            return Err(invalid());
        }
        if kind == b"IEND" {
            break;
        }
        offset = end;
    }
    Ok(())
}

/// The sentence truss gives a decode failure, in place of the decoder's own.
///
/// `docs/problems.md` describes `decode-failed` as truss's own class, and every other class
/// in that document is reached with a sentence truss wrote. The classification reads the
/// error's variant rather than its text, so nothing here depends on wording upstream may
/// change; truncation and corruption share a sentence because the variant does not separate
/// them, and the sniffers run first and have their own for a file that ends early.
fn decode_failure(media_type: MediaType, error: &image::ImageError) -> TransformError {
    let format = media_type.as_name();
    TransformError::DecodeFailed(match error {
        image::ImageError::Unsupported(_) => {
            format!("{format} file uses a feature truss cannot decode")
        }
        image::ImageError::Limits(_) => {
            format!("{format} file is larger than truss decodes")
        }
        image::ImageError::Decoding(_) | image::ImageError::IoError(_) => {
            format!("{format} image data is incomplete or corrupt")
        }
        _ => format!("{format} file could not be decoded"),
    })
}

/// Runs a codec and reports a panic inside it as the error that codec's failures produce.
///
/// truss handles bytes and sizes it did not choose, on a server, from a caller it does not
/// know. A codec that panics is therefore not a bug report but a way to take a connection
/// worker down, and on a build with `panic = "abort"` it would be a way to take the process
/// down. The panic is contained at each call that leaves truss's own code, and becomes the
/// error that call's other failures already produce, which is what `on_panic` supplies.
///
/// This is not a claim that the operation was correct. The `webp` crate's `encode` returns no
/// `Result`, so it unwraps libwebp's status; the dimensions that reach it are checked before the pipeline runs, and
/// this covers whatever else that call unwraps on. The panic message the default hook printed
/// on the way is the record that something inside went wrong.
///
/// The closure takes nothing by mutable reference and writes nothing outside itself, so there
/// is no state a panic could leave half-written; that is what [`AssertUnwindSafe`] asserts.
fn contain_codec_panic<T>(
    on_panic: impl FnOnce() -> TransformError,
    run: impl FnOnce() -> Result<T, TransformError>,
) -> Result<T, TransformError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| Err(on_panic()))
}

/// Checks whether the elapsed time exceeds the given deadline.
///
/// Called at pipeline stage boundaries when a deadline is configured. Accepts the elapsed
/// time and limit as separate values so the function can be tested without depending on
/// real wall-clock time.
fn check_deadline(elapsed: Duration, limit: Duration, stage: &str) -> Result<(), TransformError> {
    if elapsed > limit {
        return Err(TransformError::LimitExceeded(format!(
            "transform exceeded {:.0}s deadline after {stage} (elapsed: {:.1}s)",
            limit.as_secs_f64(),
            elapsed.as_secs_f64()
        )));
    }
    Ok(())
}

/// Checks the input artifact dimensions against [`MAX_DECODED_PIXELS`] before decoding.
///
/// This uses the dimensions extracted by [`crate::sniff_artifact`] during media-type detection,
/// so the check runs without allocating the full decoded pixel buffer. If the artifact metadata
/// does not contain dimensions (e.g. a truncated header), the check is skipped and the decoder
/// will handle the error downstream.
fn check_input_pixel_limit(input: &Artifact) -> Result<(), TransformError> {
    if let (Some(w), Some(h)) = (input.metadata.width, input.metadata.height) {
        let pixels = u64::from(w) * u64::from(h);
        if pixels > MAX_DECODED_PIXELS {
            return Err(TransformError::LimitExceeded(format!(
                "decoded image has {pixels} pixels, limit is {MAX_DECODED_PIXELS}"
            )));
        }
    }
    Ok(())
}

/// Resolves the dimensions `apply_resize` will produce for the given request.
///
/// When only one axis is requested the other is derived from the source aspect ratio, exactly
/// as `apply_resize` does, so callers see the real output size rather than the source size.
/// The uniform scale a fit mode applies to the source before any cropping or padding.
///
/// `contain` and `inside` shrink until both axes are within the box, so they take the
/// smaller ratio. `cover` has to overflow the box on one axis to fill it on the other, so
/// it takes the larger. `fill` scales the axes independently and has no single factor,
/// which is why it never reaches here.
fn fit_scale(source: (u32, u32), target: (u32, u32), fit: Fit) -> f64 {
    let (source_w, source_h) = (f64::from(source.0), f64::from(source.1));
    let (target_w, target_h) = (f64::from(target.0), f64::from(target.1));
    match fit {
        Fit::Contain | Fit::Inside => f64::min(target_w / source_w, target_h / source_h),
        Fit::Cover => f64::max(target_w / source_w, target_h / source_h),
        Fit::Fill => 1.0,
    }
}

/// Applies a scale factor to both axes, never producing a zero dimension.
fn scale_both(source: (u32, u32), scale: f64) -> (u32, u32) {
    let scaled_w = (f64::from(source.0) * scale).round().max(1.0);
    let scaled_h = (f64::from(source.1) * scale).round().max(1.0);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "float-to-integer casts saturate in Rust, so the value is at least 1 from `max(1.0)` and at most u32::MAX, and the fraction was already rounded away"
    )]
    (scaled_w as u32, scaled_h as u32)
}

/// The size the source is scaled to for a fit mode, before padding or cropping.
///
/// `without_enlargement` clamps the scale at 1.0 rather than being folded into any one fit
/// mode: whether a request may upscale is a separate question from how it fits the box, and
/// every mode has a meaningful answer to it.
fn fit_content_size(
    source: (u32, u32),
    target: (u32, u32),
    fit: Fit,
    without_enlargement: bool,
) -> (u32, u32) {
    if fit == Fit::Fill {
        // Fill stretches each axis on its own, so the clamp applies per axis.
        return if without_enlargement {
            (target.0.min(source.0), target.1.min(source.1))
        } else {
            target
        };
    }

    let scale = fit_scale(source, target, fit);
    let scale = if without_enlargement {
        scale.min(1.0)
    } else {
        scale
    };
    scale_both(source, scale)
}

/// The size the content is scaled to, before any padding or cropping the fit mode adds.
///
/// This is the buffer a resize materializes, which is not the size it returns: `contain`
/// pads the content out to the box afterwards and `cover` crops it back to the box, so for
/// those two the content and the output differ. [`resolved_output_dimensions`] answers the
/// other half. The SVG codec rasterizes at this size so a vector source is drawn once, at
/// one uniform scale, and then goes through the same padding and cropping as a raster one.
pub(crate) fn resize_content_size(
    source: (u32, u32),
    width: Option<u32>,
    height: Option<u32>,
    fit: Option<Fit>,
    without_enlargement: bool,
) -> (u32, u32) {
    match (width, height) {
        (None, None) => source,
        // A single axis is a scale request, so the content is the whole output.
        (Some(_), None) | (None, Some(_)) => {
            resolved_output_dimensions(source, width, height, fit, without_enlargement)
        }
        (Some(target_width), Some(target_height)) => fit_content_size(
            source,
            (target_width, target_height),
            fit.unwrap_or(Fit::Contain),
            without_enlargement,
        ),
    }
}

/// The final output size of a resize request, canvas included.
///
/// This is what [`check_output_pixel_limit`] measures and what [`apply_resize`] produces, so
/// the limit is always applied to the size that actually gets allocated. `contain` reports
/// the requested box because it pads out to it; `inside` reports the scaled content, which is
/// the whole difference between the two modes.
pub(crate) fn resolved_output_dimensions(
    current: (u32, u32),
    width: Option<u32>,
    height: Option<u32>,
    fit: Option<Fit>,
    without_enlargement: bool,
) -> (u32, u32) {
    let (current_w, current_h) = current;
    match (width, height) {
        (None, None) => current,
        // A single axis is a scale request: the other axis follows from the aspect ratio.
        (Some(target_width), None) => {
            let target_width = if without_enlargement {
                target_width.min(current_w)
            } else {
                target_width
            };
            (
                target_width,
                scale_dimension(current_h, target_width, current_w),
            )
        }
        (None, Some(target_height)) => {
            let target_height = if without_enlargement {
                target_height.min(current_h)
            } else {
                target_height
            };
            (
                scale_dimension(current_w, target_height, current_h),
                target_height,
            )
        }
        (Some(target_width), Some(target_height)) => {
            let target = (target_width, target_height);
            let fit = fit.unwrap_or(Fit::Contain);
            let content = fit_content_size(current, target, fit, without_enlargement);
            match fit {
                // Contain pads out to the requested box, so that is the output size.
                Fit::Contain => target,
                // Inside returns the scaled content itself, with no padding.
                Fit::Inside => content,
                // Fill's content size is already the target, clamped when asked.
                Fit::Fill => content,
                // Cover crops back to the box. It can only fall short of it when
                // `without_enlargement` stopped the scale from reaching it.
                Fit::Cover => (target.0.min(content.0), target.1.min(content.1)),
            }
        }
    }
}

/// Checks the output dimensions against [`MAX_OUTPUT_PIXELS`] and the output format's own
/// ceiling, before resize allocation.
///
/// Computes the effective output pixel count from the requested dimensions and the current
/// image size, deriving the omitted axis from the aspect ratio the same way `apply_resize`
/// does. The check runs before `apply_resize` so that oversized output buffers are never
/// allocated.
///
/// The format's ceiling is checked here rather than at the encoder because the encoder is the
/// last step: a size no encoder can write used to cost a full decode and resize before it was
/// refused, and was then reported as an encoder failure, which is a 500 for a request the
/// caller's own parameters made impossible. Both numbers come from the same dimensions, so
/// asking about the second costs nothing beyond two comparisons.
fn check_output_pixel_limit(
    image: &DynamicImage,
    width: Option<u32>,
    height: Option<u32>,
    fit: Option<Fit>,
    without_enlargement: bool,
    format: MediaType,
) -> Result<(), TransformError> {
    let source = image.dimensions();

    // `cover` scales the source until it covers the box on both axes and crops afterwards,
    // so the buffer it materializes is larger than the size it returns, without bound as the
    // two aspect ratios diverge. Check that buffer here, from dimensions alone, the way
    // `check_rotated_pixel_limit` does: nothing between this point and the allocation looks
    // at it, and the allocation is what aborts the process.
    if let (Some(target_w), Some(target_h)) = (width, height)
        && fit.unwrap_or(Fit::Contain) == Fit::Cover
    {
        let (content_w, content_h) = fit_content_size(
            source,
            (target_w, target_h),
            Fit::Cover,
            without_enlargement,
        );
        let pixels = u64::from(content_w) * u64::from(content_h);
        if pixels > MAX_OUTPUT_PIXELS {
            return Err(TransformError::LimitExceeded(format!(
                "fit=cover scales {}x{} to {content_w}x{content_h} ({pixels} pixels) before cropping to {target_w}x{target_h}, limit is {MAX_OUTPUT_PIXELS}",
                source.0, source.1
            )));
        }
    }

    let (out_w, out_h) =
        resolved_output_dimensions(source, width, height, fit, without_enlargement);
    let pixels = u64::from(out_w) * u64::from(out_h);
    if pixels > MAX_OUTPUT_PIXELS {
        return Err(TransformError::LimitExceeded(format!(
            "output image would have {pixels} pixels, limit is {MAX_OUTPUT_PIXELS}"
        )));
    }
    check_output_format_dimensions(format, out_w, out_h)
}

/// Rejects an output the requested format cannot hold on one of its axes.
///
/// Split from the pixel check so the SVG codec can ask the same question about the canvas it
/// resolves, before it rasterizes: both codecs reach [`apply_pixel_stages`] eventually, and a
/// drawing that is refused there has already paid for the rendering.
pub(crate) fn check_output_format_dimensions(
    format: MediaType,
    width: u32,
    height: u32,
) -> Result<(), TransformError> {
    let Some(ceiling) = format.max_output_dimension() else {
        return Ok(());
    };
    if width <= ceiling && height <= ceiling {
        return Ok(());
    }
    Err(TransformError::LimitExceeded(format!(
        "{} output cannot be {width}x{height}: the format holds at most {ceiling} pixels on an axis",
        format.as_name()
    )))
}

/// Applies the input's EXIF orientation, reading the tag the way `inspect` reports it.
///
/// Both go through [`crate::core::exif_orientation`], so what `inspect` says a file is
/// tagged with and what `convert` does about it cannot disagree, in any of the containers
/// that can carry the tag.
fn apply_auto_orientation(image: DynamicImage, input: &Artifact) -> DynamicImage {
    match crate::core::exif_orientation(input.media_type, &input.bytes) {
        Some(orientation) => apply_exif_orientation(image, orientation),
        None => image,
    }
}

fn apply_exif_orientation(image: DynamicImage, orientation: u16) -> DynamicImage {
    match orientation {
        2 => image.fliph(),
        3 => image.rotate180(),
        4 => image.flipv(),
        5 => image.fliph().rotate270(),
        6 => image.rotate90(),
        7 => image.fliph().rotate90(),
        8 => image.rotate270(),
        _ => image,
    }
}

/// Rotates an image clockwise by any whole number of degrees.
///
/// A multiple of 90 keeps the exact path: those only permute pixels, so resampling them
/// would lose sharpness for nothing. Any other angle goes through [`rotate_arbitrary`].
///
/// Reached from [`apply_pixel_stages`], so a rasterized drawing gets the same quarter-turn
/// shortcut, bounding box, background rule, and pixel limit as any other raster input.
///
/// # Errors
///
/// Returns [`TransformError::LimitExceeded`] when the rotated bounding box would exceed
/// [`MAX_OUTPUT_PIXELS`].
fn apply_rotation(
    image: DynamicImage,
    rotation: Rotation,
    background: Option<Rgba8>,
    output_format: MediaType,
) -> Result<DynamicImage, TransformError> {
    match rotation.quarter_turns() {
        Some(0) => Ok(image),
        Some(1) => Ok(image.rotate90()),
        Some(2) => Ok(image.rotate180()),
        Some(3) => Ok(image.rotate270()),
        _ => rotate_arbitrary(image, rotation, background, output_format),
    }
}

/// The output size that holds a rotated image whole.
///
/// The corners of the source sweep out a larger axis-aligned box, so the canvas grows: a
/// 45-degree turn of a square needs about 1.41x each side. Cropping back to the original
/// size instead would silently cut the corners off, so the box expands and the exposed
/// area is filled with the background color.
pub(crate) fn rotated_bounding_box(width: u32, height: u32, degrees: u16) -> (u32, u32) {
    // Quarter turns are exact, and must be computed exactly: `cos(90f64.to_radians())` is
    // 6.1e-17 rather than 0, so the general formula rounds 8.0 up to 9 and reports a canvas
    // one pixel too large.
    match degrees {
        0 | 180 => return (width, height),
        90 | 270 => return (height, width),
        _ => {}
    }

    let radians = f64::from(degrees).to_radians();
    let (sin, cos) = radians.sin_cos();
    let (w, h) = (f64::from(width), f64::from(height));
    let out_w = (w * cos.abs() + h * sin.abs()).ceil().max(1.0);
    let out_h = (w * sin.abs() + h * cos.abs()).ceil().max(1.0);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "float-to-integer casts saturate in Rust, so the value is at least 1 from `max(1.0)` and at most u32::MAX, and the fraction was already taken up by `ceil`"
    )]
    (out_w as u32, out_h as u32)
}

/// Checks the rotated canvas against [`MAX_OUTPUT_PIXELS`], returning its size.
///
/// A 45-degree turn roughly doubles the pixel count, and the input budget
/// ([`MAX_DECODED_PIXELS`]) is larger than the output one, so a legal input can rotate into
/// an illegal output. This runs on dimensions alone, before the canvas is allocated.
///
/// # Errors
///
/// Returns [`TransformError::LimitExceeded`] when the rotated canvas would be too large.
fn check_rotated_pixel_limit(
    width: u32,
    height: u32,
    degrees: u16,
) -> Result<(u32, u32), TransformError> {
    let (out_w, out_h) = rotated_bounding_box(width, height, degrees);
    let pixels = u64::from(out_w) * u64::from(out_h);
    if pixels > MAX_OUTPUT_PIXELS {
        return Err(TransformError::LimitExceeded(format!(
            "rotating {width}x{height} by {degrees} degrees needs a {out_w}x{out_h} canvas ({pixels} pixels), limit is {MAX_OUTPUT_PIXELS}"
        )));
    }
    Ok((out_w, out_h))
}

/// Rotates by an angle that is not a quarter turn, sampling with bilinear interpolation.
///
/// Works backwards from the destination: every output pixel is mapped through the inverse
/// rotation to a source coordinate and sampled there, which is what leaves no unwritten
/// gaps between pixels the way a forward mapping would.
///
/// Sampling happens in premultiplied alpha. Interpolating straight RGBA next to a
/// transparent pixel pulls that pixel's meaningless color into the result, which shows up
/// as a dark or white fringe along the rotated edge. Off-image samples read as the
/// background color, so the boundary anti-aliases into the fill instead of against it.
fn rotate_arbitrary(
    image: DynamicImage,
    rotation: Rotation,
    background: Option<Rgba8>,
    output_format: MediaType,
) -> Result<DynamicImage, TransformError> {
    let source = image.to_rgba8();
    let (src_w, src_h) = source.dimensions();
    let degrees = rotation.as_degrees();
    let (out_w, out_h) = check_rotated_pixel_limit(src_w, src_h, degrees)?;

    let fill = background_pixel(background, output_format);
    let fill_premultiplied = premultiply(fill);

    let radians = f64::from(degrees).to_radians();
    let (sin, cos) = radians.sin_cos();
    let (src_cx, src_cy) = (f64::from(src_w) / 2.0, f64::from(src_h) / 2.0);
    let (out_cx, out_cy) = (f64::from(out_w) / 2.0, f64::from(out_h) / 2.0);

    let mut canvas = RgbaImage::from_pixel(out_w, out_h, fill);
    for y in 0..out_h {
        let dy = f64::from(y) + 0.5 - out_cy;
        for x in 0..out_w {
            let dx = f64::from(x) + 0.5 - out_cx;
            // Inverse of a clockwise rotation in image coordinates, where y grows downward.
            let sx = dx.mul_add(cos, dy * sin) + src_cx - 0.5;
            let sy = dx.mul_add(-sin, dy * cos) + src_cy - 0.5;
            canvas.put_pixel(x, y, sample_bilinear(&source, sx, sy, fill_premultiplied));
        }
    }

    Ok(DynamicImage::ImageRgba8(canvas))
}

/// Converts a pixel to premultiplied alpha as `f64` channels.
fn premultiply(pixel: Rgba<u8>) -> [f64; 4] {
    let alpha = f64::from(pixel[3]) / 255.0;
    [
        f64::from(pixel[0]) * alpha,
        f64::from(pixel[1]) * alpha,
        f64::from(pixel[2]) * alpha,
        f64::from(pixel[3]),
    ]
}

/// Samples a source image at fractional coordinates, blending the four nearest pixels.
///
/// Coordinates outside the image read as `outside`, which is the background in
/// premultiplied form. Sampling and blending both happen premultiplied; the result is
/// divided back out so the caller gets straight alpha again.
fn sample_bilinear(source: &RgbaImage, x: f64, y: f64, outside: [f64; 4]) -> Rgba<u8> {
    let x0 = x.floor();
    let y0 = y.floor();
    let fx = x - x0;
    let fy = y - y0;

    #[allow(
        clippy::cast_possible_truncation,
        reason = "the values were floored already, and a float-to-integer cast saturates, so a coordinate beyond i64 still lands outside the image"
    )]
    let (x0, y0) = (x0 as i64, y0 as i64);

    let at = |px: i64, py: i64| -> [f64; 4] {
        if px < 0 || py < 0 {
            return outside;
        }
        #[allow(
            clippy::cast_sign_loss,
            reason = "the check above returned for a negative coordinate, so both are non-negative here"
        )]
        let (px, py) = (px as u32, py as u32);
        if px >= source.width() || py >= source.height() {
            return outside;
        }
        premultiply(*source.get_pixel(px, py))
    };

    let top_left = at(x0, y0);
    let top_right = at(x0 + 1, y0);
    let bottom_left = at(x0, y0 + 1);
    let bottom_right = at(x0 + 1, y0 + 1);

    let mut blended = [0.0_f64; 4];
    for channel in 0..4 {
        let top = top_left[channel] * (1.0 - fx) + top_right[channel] * fx;
        let bottom = bottom_left[channel] * (1.0 - fx) + bottom_right[channel] * fx;
        blended[channel] = top * (1.0 - fy) + bottom * fy;
    }

    let alpha = blended[3];
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the value is rounded and clamped to 0..=255 before the cast"
    )]
    let to_u8 = |value: f64| value.round().clamp(0.0, 255.0) as u8;

    if alpha <= 0.0 {
        return Rgba([0, 0, 0, 0]);
    }
    let scale = 255.0 / alpha;
    Rgba([
        to_u8(blended[0] * scale),
        to_u8(blended[1] * scale),
        to_u8(blended[2] * scale),
        to_u8(alpha),
    ])
}

/// Takes the region the crop names out of the image.
///
/// Reached from [`apply_pixel_stages`], so a rectangle means the same thing whether the
/// source was a raster file or a drawing.
fn apply_crop(image: DynamicImage, crop: CropRegion) -> Result<DynamicImage, TransformError> {
    let (iw, ih) = image.dimensions();
    if crop.x.saturating_add(crop.width) > iw || crop.y.saturating_add(crop.height) > ih {
        return Err(TransformError::InvalidOptions(format!(
            "crop region {}x{}+{}+{} exceeds image bounds {}x{}",
            crop.width, crop.height, crop.x, crop.y, iw, ih
        )));
    }
    Ok(image.crop_imm(crop.x, crop.y, crop.width, crop.height))
}

/// Resizes according to the fit mode, the enlargement policy, and the requested box.
///
/// The argument list is long because a resize genuinely depends on all of it, and bundling
/// the parameters into a struct would only move the same fields somewhere else while adding
/// a type that nothing outside this function would use.
#[allow(
    clippy::too_many_arguments,
    reason = "a resize depends on every argument, as the paragraph above says"
)]
fn apply_resize(
    image: DynamicImage,
    width: Option<u32>,
    height: Option<u32>,
    fit: Option<Fit>,
    position: Position,
    background: Option<Rgba8>,
    output_format: MediaType,
    without_enlargement: bool,
) -> DynamicImage {
    let source = image.dimensions();

    match (width, height) {
        (None, None) => image,
        // Single-axis resize derives the other axis from the aspect ratio. The same helper
        // backs `check_output_pixel_limit`, so the limit is applied to the real output size.
        (Some(_), None) | (None, Some(_)) => {
            let (target_width, target_height) =
                resolved_output_dimensions(source, width, height, fit, without_enlargement);
            if (target_width, target_height) == source {
                return image;
            }
            resize_image(image, target_width, target_height)
        }
        (Some(target_width), Some(target_height)) => {
            let fit = fit.unwrap_or(Fit::Contain);
            let (content_width, content_height) =
                resize_content_size(source, width, height, Some(fit), without_enlargement);

            match fit {
                Fit::Fill | Fit::Inside => {
                    // Both write the content size straight out. Fill got there by scaling the
                    // axes independently, Inside by one shared factor, and neither pads.
                    if (content_width, content_height) == source {
                        return image;
                    }
                    resize_image(image, content_width, content_height)
                }
                Fit::Contain => {
                    let resized = if (content_width, content_height) == source {
                        image
                    } else {
                        resize_image(image, content_width, content_height)
                    };
                    pad_to_box(
                        resized,
                        target_width,
                        target_height,
                        position,
                        background,
                        output_format,
                    )
                }
                Fit::Cover => cover_to_box(
                    image,
                    content_width,
                    content_height,
                    target_width,
                    target_height,
                    position,
                    background,
                    output_format,
                ),
            }
        }
    }
}

/// Scales to exactly `width` by `height`.
fn resize_image(image: DynamicImage, width: u32, height: u32) -> DynamicImage {
    if image.dimensions() == (width, height) {
        return image;
    }
    if !image_has_transparency(&image) {
        return image.resize_exact(width, height, FilterType::Lanczos3);
    }
    filter_premultiplied(image, |view| {
        imageops::resize(view, width, height, FilterType::Lanczos3)
    })
}

/// Applies a Gaussian blur.
fn blur_image(image: DynamicImage, sigma: f32) -> DynamicImage {
    if !image_has_transparency(&image) {
        return image.blur(sigma);
    }
    filter_premultiplied(image, |view| imageops::blur(view, sigma))
}

/// Applies an unsharp mask to every channel that differs from the blurred image by more than
/// one 8-bit level.
fn sharpen_image(image: DynamicImage, sigma: f32) -> DynamicImage {
    if !image_has_transparency(&image) {
        return image.unsharpen(sigma, 1);
    }
    filter_premultiplied(image, |view| {
        imageops::unsharpen(view, sigma, i32::from(PREMULTIPLIED_LEVEL))
    })
}

/// Runs a filter that mixes neighboring pixels over premultiplied alpha.
///
/// A fully transparent pixel still stores a color. Mixed as straight RGBA, that color shows
/// up in the visible pixels next to it. Premultiplied, it weighs nothing.
///
/// The samples are 16 bits wide while premultiplied, because a color multiplied by a low
/// alpha does not fit in 8 bits without losing levels.
fn filter_premultiplied(
    image: DynamicImage,
    filter: impl FnOnce(&Premultiplied) -> ImageBuffer<Rgba<u16>, Vec<u16>>,
) -> DynamicImage {
    let view = Premultiplied(image.into_rgba8());
    let filtered = filter(&view);
    let mut output = view
        .0
        .buffer_with_dimensions(filtered.width(), filtered.height());
    drop(view);
    for (out, pixel) in output.pixels_mut().zip(filtered.pixels()) {
        *out = from_premultiplied16(*pixel);
    }
    DynamicImage::ImageRgba8(output)
}

/// Presents an image to a filter as premultiplied, without a second copy of it in memory.
struct Premultiplied(RgbaImage);

impl GenericImageView for Premultiplied {
    type Pixel = Rgba<u16>;

    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions()
    }

    fn get_pixel(&self, x: u32, y: u32) -> Rgba<u16> {
        to_premultiplied16(*self.0.get_pixel(x, y))
    }
}

/// One 8-bit level of alpha in the 16-bit premultiplied samples.
///
/// Full alpha is 255 * 128, about half of what a sample holds. Lanczos and the unsharp mask
/// overshoot next to an edge, by less than a factor of two. Without the headroom the alpha
/// would be cut off at its maximum while the color kept growing, which brightens the edge.
const PREMULTIPLIED_LEVEL: u16 = 128;

/// Converts a pixel to premultiplied alpha at 16 bits a channel.
fn to_premultiplied16(pixel: Rgba<u8>) -> Rgba<u16> {
    let alpha = u32::from(pixel[3]) * u32::from(PREMULTIPLIED_LEVEL);
    let scale = |color: u8| ((u32::from(color) * alpha + 127) / 255) as u16;
    Rgba([
        scale(pixel[0]),
        scale(pixel[1]),
        scale(pixel[2]),
        u16::from(pixel[3]) * PREMULTIPLIED_LEVEL,
    ])
}

/// Converts back to straight alpha at 8 bits a channel.
fn from_premultiplied16(pixel: Rgba<u16>) -> Rgba<u8> {
    let alpha = u32::from(pixel[3]);
    let level = u32::from(PREMULTIPLIED_LEVEL);
    let narrowed = ((alpha + level / 2) / level).min(255) as u8;
    if narrowed == 0 {
        return Rgba([0, 0, 0, 0]);
    }
    let color = |value: u16| ((u32::from(value) * 255 + alpha / 2) / alpha).min(255) as u8;
    Rgba([color(pixel[0]), color(pixel[1]), color(pixel[2]), narrowed])
}

/// Composites the watermark onto the image at the given position, opacity, and margin.
///
/// Reached from [`apply_pixel_stages`], so an overlay lands in the same place at the same
/// opacity whether the source was a raster file or a drawing.
fn apply_watermark(
    image: DynamicImage,
    watermark: &WatermarkInput,
) -> Result<DynamicImage, TransformError> {
    // Early rejection using metadata dimensions (before allocating/decoding).
    let (main_w, main_h) = image.dimensions();
    if let (Some(meta_w), Some(meta_h)) = (
        watermark.image.metadata.width,
        watermark.image.metadata.height,
    ) {
        check_watermark_fits(meta_w, meta_h, main_w, main_h, watermark)?;
    }

    if let (Some(w), Some(h)) = (
        watermark.image.metadata.width,
        watermark.image.metadata.height,
    ) {
        let pixels = u64::from(w) * u64::from(h);
        if pixels > crate::core::MAX_WATERMARK_PIXELS {
            return Err(TransformError::LimitExceeded(format!(
                "watermark image has {pixels} pixels, limit is {}",
                crate::core::MAX_WATERMARK_PIXELS
            )));
        }
    }
    check_input_pixel_limit(&watermark.image)?;
    validate_container(&watermark.image)?;
    let wm_image = decode_input(&watermark.image)?;

    // Cross-check decoded dimensions against header-declared size to detect
    // malformed files that claim small dimensions but decode larger (#104).
    let (decoded_w, decoded_h) = wm_image.dimensions();
    if let (Some(meta_w), Some(meta_h)) = (
        watermark.image.metadata.width,
        watermark.image.metadata.height,
    ) && (decoded_w != meta_w || decoded_h != meta_h)
    {
        return Err(TransformError::InvalidInput(format!(
            "watermark decoded dimensions ({decoded_w}x{decoded_h}) \
             do not match header-declared size ({meta_w}x{meta_h})"
        )));
    }

    let mut wm_rgba = wm_image.to_rgba8();

    // Apply opacity by scaling the alpha channel of the watermark.
    let opacity_scale = f32::from(watermark.opacity) / 100.0;
    for pixel in wm_rgba.pixels_mut() {
        pixel.0[3] = (f32::from(pixel.0[3]) * opacity_scale) as u8;
    }

    let (main_w, main_h) = image.dimensions();
    let (wm_w, wm_h) = wm_rgba.dimensions();
    let margin = watermark.margin;

    check_watermark_fits(wm_w, wm_h, main_w, main_h, watermark)?;

    let (x, y) = watermark_offset(main_w, main_h, wm_w, wm_h, watermark.position, margin);

    let mut canvas = image.to_rgba8();
    imageops::overlay(&mut canvas, &wm_rgba, i64::from(x), i64::from(y));

    Ok(DynamicImage::ImageRgba8(canvas))
}

/// Returns the margin the given position actually consumes on each axis.
///
/// A centered watermark is not pushed away from any edge, and an edge-centered one is
/// only pushed away from the edge it sits on.
fn watermark_margins(position: Position, margin: u32) -> (u32, u32) {
    match position {
        Position::Center => (0, 0),
        Position::Top | Position::Bottom => (0, margin),
        Position::Left | Position::Right => (margin, 0),
        // Corners: TopLeft, TopRight, BottomLeft, BottomRight.
        _ => (margin, margin),
    }
}

/// Rejects a watermark that cannot be placed inside the output at the requested margin.
///
/// The message reports both sizes and the margin because either one can be what does not
/// fit. Saying only "watermark image is too large" sent readers off to shrink an image
/// that was fine, when a margin wider than the output was the real cause. u64 arithmetic
/// keeps a large margin from wrapping a u32 into a size that appears to fit.
fn check_watermark_fits(
    wm_w: u32,
    wm_h: u32,
    main_w: u32,
    main_h: u32,
    watermark: &WatermarkInput,
) -> Result<(), TransformError> {
    let (margin_x, margin_y) = watermark_margins(watermark.position, watermark.margin);
    if u64::from(wm_w) + u64::from(margin_x) <= u64::from(main_w)
        && u64::from(wm_h) + u64::from(margin_y) <= u64::from(main_h)
    {
        return Ok(());
    }
    Err(TransformError::InvalidOptions(format!(
        "watermark {wm_w}x{wm_h} with a {}px margin does not fit a {main_w}x{main_h} output",
        watermark.margin
    )))
}

/// Calculates the top-left offset for a watermark given the main image dimensions,
/// watermark dimensions, position, and margin.
fn watermark_offset(
    main_w: u32,
    main_h: u32,
    wm_w: u32,
    wm_h: u32,
    position: Position,
    margin: u32,
) -> (u32, u32) {
    match position {
        Position::TopLeft => (margin, margin),
        Position::Top => ((main_w.saturating_sub(wm_w)) / 2, margin),
        Position::TopRight => (main_w.saturating_sub(wm_w).saturating_sub(margin), margin),
        Position::Left => (margin, (main_h.saturating_sub(wm_h)) / 2),
        Position::Center => (
            (main_w.saturating_sub(wm_w)) / 2,
            (main_h.saturating_sub(wm_h)) / 2,
        ),
        Position::Right => (
            main_w.saturating_sub(wm_w).saturating_sub(margin),
            (main_h.saturating_sub(wm_h)) / 2,
        ),
        Position::BottomLeft => (margin, main_h.saturating_sub(wm_h).saturating_sub(margin)),
        Position::Bottom => (
            (main_w.saturating_sub(wm_w)) / 2,
            main_h.saturating_sub(wm_h).saturating_sub(margin),
        ),
        Position::BottomRight => (
            main_w.saturating_sub(wm_w).saturating_sub(margin),
            main_h.saturating_sub(wm_h).saturating_sub(margin),
        ),
    }
}

fn scale_dimension(source: u32, target: u32, reference: u32) -> u32 {
    let scaled = ((f64::from(source) * f64::from(target)) / f64::from(reference)).round();
    scaled.max(1.0) as u32
}

fn pad_to_box(
    image: DynamicImage,
    target_width: u32,
    target_height: u32,
    position: Position,
    background: Option<Rgba8>,
    output_format: MediaType,
) -> DynamicImage {
    let resized = image.to_rgba8();
    let (content_width, content_height) = resized.dimensions();
    let fill = background_pixel(background, output_format);
    let mut canvas = RgbaImage::from_pixel(target_width, target_height, fill);
    let (x, y) = position_offset(
        target_width,
        target_height,
        content_width,
        content_height,
        position,
    );

    place_on_canvas(&mut canvas, &resized, i64::from(x), i64::from(y), fill);
    DynamicImage::ImageRgba8(canvas)
}

/// Scales to `resized_*` and crops back to the box, anchored by `position`.
///
/// The crop box is clamped to the scaled image. Normally the scaled image covers the target
/// on both axes and the clamp is a no-op; it only bites when `without_enlargement` stopped
/// the scale from reaching the box, in which case the output is legitimately smaller than
/// requested rather than padded out to it.
#[allow(
    clippy::too_many_arguments,
    reason = "the scaled size, the box, the anchor, the background, and the output format are each needed, and they come from different stages of the resize"
)]
fn cover_to_box(
    image: DynamicImage,
    resized_width: u32,
    resized_height: u32,
    target_width: u32,
    target_height: u32,
    position: Position,
    background: Option<Rgba8>,
    output_format: MediaType,
) -> DynamicImage {
    let resized = resize_image(image, resized_width, resized_height).into_rgba8();

    let crop_width = target_width.min(resized_width);
    let crop_height = target_height.min(resized_height);

    if resized_width == crop_width && resized_height == crop_height {
        return DynamicImage::ImageRgba8(resized);
    }

    let fill = background_pixel(background, output_format);
    let mut canvas = RgbaImage::from_pixel(crop_width, crop_height, fill);
    let (crop_x, crop_y) = position_offset(
        resized_width,
        resized_height,
        crop_width,
        crop_height,
        position,
    );
    let cropped = imageops::crop_imm(&resized, crop_x, crop_y, crop_width, crop_height).to_image();

    place_on_canvas(&mut canvas, &cropped, 0, 0, fill);
    DynamicImage::ImageRgba8(canvas)
}

fn position_offset(
    container_width: u32,
    container_height: u32,
    content_width: u32,
    content_height: u32,
    position: Position,
) -> (u32, u32) {
    let horizontal_space = container_width.saturating_sub(content_width);
    let vertical_space = container_height.saturating_sub(content_height);

    let x = match position {
        Position::Center | Position::Top | Position::Bottom => horizontal_space / 2,
        Position::Left | Position::TopLeft | Position::BottomLeft => 0,
        Position::Right | Position::TopRight | Position::BottomRight => horizontal_space,
    };

    let y = match position {
        Position::Center | Position::Left | Position::Right => vertical_space / 2,
        Position::Top | Position::TopLeft | Position::TopRight => 0,
        Position::Bottom | Position::BottomLeft | Position::BottomRight => vertical_space,
    };

    (x, y)
}

/// Puts the image onto a canvas of `fill`, as the image would look laid over that fill.
///
/// Over a fill with any opacity the image is composited, so a partly transparent pixel shows
/// the background through it. Over a fully transparent fill compositing changes nothing in
/// exact arithmetic, but `imageops::overlay` blends in floating point and rounds, which moved
/// a channel of a partly transparent pixel by one level. Copying the pixels is the exact
/// answer there, so a `contain` or `cover` that only pads or crops returns them unchanged.
fn place_on_canvas(canvas: &mut RgbaImage, image: &RgbaImage, x: i64, y: i64, fill: Rgba<u8>) {
    if fill[3] == 0 {
        imageops::replace(canvas, image, x, y);
    } else {
        imageops::overlay(canvas, image, x, y);
    }
}

fn background_pixel(background: Option<Rgba8>, output_format: MediaType) -> Rgba<u8> {
    match background {
        Some(color) => Rgba([color.r, color.g, color.b, color.a]),
        None if matches!(output_format, MediaType::Jpeg | MediaType::Bmp) => {
            Rgba([255, 255, 255, 255])
        }
        None => Rgba([0, 0, 0, 0]),
    }
}

fn try_passthrough_lossless_optimization(
    normalized: &NormalizedTransformRequest,
) -> Result<Option<TransformResult>, TransformError> {
    if normalized.options.optimize != OptimizeMode::Lossless {
        return Ok(None);
    }

    match normalized.options.format {
        MediaType::Jpeg => {
            if !is_passthrough_lossless_request(normalized) {
                return Err(TransformError::CapabilityMissing(lossless_jpeg_refusal(
                    normalized,
                )));
            }

            let bytes = optimize_jpeg_bytes_losslessly(
                &normalized.input.bytes,
                normalized.options.metadata_policy,
            )?;

            // Read back rather than copied from the input: the policy may have dropped the
            // segment that carried it, and this is what `inspect` reports for the output.
            let orientation = crate::core::exif_orientation(MediaType::Jpeg, &bytes);
            let mut warnings = Vec::new();
            if let Some(warning) = dropped_orientation_warning(
                &normalized.input,
                normalized.options.auto_orient,
                orientation,
            ) {
                warnings.push(warning);
            }

            Ok(Some(TransformResult {
                artifact: Artifact::new(
                    bytes,
                    normalized.options.format,
                    ArtifactMetadata {
                        orientation,
                        ..normalized.input.metadata.clone()
                    },
                ),
                warnings,
            }))
        }
        _ => Ok(None),
    }
}

fn is_passthrough_lossless_request(normalized: &NormalizedTransformRequest) -> bool {
    normalized.input.media_type == normalized.options.format
        && normalized.options.width.is_none()
        && normalized.options.height.is_none()
        && normalized.options.quality.is_none()
        && normalized.options.background.is_none()
        && normalized.options.rotate.is_identity()
        && normalized.options.crop.is_none()
        && normalized.options.blur.is_none()
        && normalized.options.sharpen.is_none()
        && !normalized.options.grayscale
        && normalized.watermark.is_none()
        // Auto-orientation is satisfied either by there being nothing to apply, or by the
        // tag surviving into the output: the stored pixels and the retained tag then
        // describe the same picture they described in the input, and rotating them —
        // which would need a decode and a re-encode, and so would not be lossless — is
        // not what makes the result correct.
        && (!normalized.options.auto_orient
            || auto_orientation_is_noop(&normalized.input)
            || metadata_policy_retains_exif(normalized.options.metadata_policy))
}

/// Reports whether this policy copies a JPEG's Exif APP1 segment through.
///
/// Asked of the same function that does the copying, so the two cannot disagree.
fn metadata_policy_retains_exif(metadata_policy: MetadataPolicy) -> bool {
    should_keep_jpeg_segment(0xE1, b"Exif\0\0", metadata_policy)
}

/// The input's own bytes, when the request may return them and they are smaller.
///
/// `optimize` exists to make a file smaller, so handing back more bytes than it was given is
/// a failure of the command whatever the encoder decided. It happens: a flat-colour JPEG
/// re-encodes larger than whatever wrote it, and an indexed-colour PNG has no encoder here
/// at all, so it comes back as truecolour and grows by half again.
///
/// The input is a legal answer only when nothing about the pixels was asked to change and
/// the metadata policy is already satisfied by the file as it stands, which is what
/// `is_passthrough_lossless_request` and the per-format checks below decide.
///
/// This holds for `lossy` as much as for the other two. Asking for a lossy optimization is
/// asking for the smallest acceptable file, not for a re-encode at any price, and a caller
/// who does want a particular encode names a `quality` — which `is_passthrough_lossless_request`
/// already treats as disqualifying. A `targetQuality` does not disqualify it: the input
/// scores perfectly against itself and is smaller than any re-encode that also meets the
/// target, so it is the best answer to the question that was asked.
///
/// `none` is the one mode that never passes through, because it is the mode that says no
/// optimization was requested at all.
fn smaller_passthrough(normalized: &NormalizedTransformRequest, encoded: &[u8]) -> Option<Vec<u8>> {
    if matches!(normalized.options.optimize, OptimizeMode::None)
        || !is_passthrough_lossless_request(normalized)
    {
        return None;
    }

    let candidate = match normalized.options.format {
        MediaType::Jpeg => optimize_jpeg_bytes_losslessly(
            &normalized.input.bytes,
            normalized.options.metadata_policy,
        )
        .ok()?,
        MediaType::Png => png_bytes_satisfying_metadata_policy(
            &normalized.input.bytes,
            normalized.options.metadata_policy,
        )?,
        MediaType::Webp => webp_bytes_satisfying_metadata_policy(
            &normalized.input.bytes,
            normalized.options.metadata_policy,
        )?,
        _ => return None,
    };

    (candidate.len() < encoded.len()).then_some(candidate)
}

/// Returns the PNG with the metadata chunks the policy removes taken out, or `None` when
/// the container cannot be walked.
///
/// The chunks truss treats as metadata are the closed set named right here: one of those is
/// dropped and every other chunk is copied through, which is what "the policy says nothing
/// about it" means, and it is what [`webp_bytes_satisfying_metadata_policy`] already does for
/// the other container with an ancillary chunk space. Declining to produce a candidate at all
/// when the file carried something to strip left the size guarantee holding only for a PNG
/// with no metadata, which almost nothing writes.
fn png_bytes_satisfying_metadata_policy(
    bytes: &[u8],
    metadata_policy: MetadataPolicy,
) -> Option<Vec<u8>> {
    if metadata_policy == MetadataPolicy::KeepAll {
        return Some(bytes.to_vec());
    }

    // The chunks truss treats as metadata: an ICC profile, EXIF, and the three text forms
    // that carry XMP and comments. Everything else is either critical or a rendering hint
    // the policy says nothing about.
    const METADATA_CHUNKS: [&[u8; 4]; 5] = [b"iCCP", b"eXIf", b"tEXt", b"zTXt", b"iTXt"];

    let kept: &[u8; 4] = match metadata_policy {
        MetadataPolicy::PreserveIcc => b"iCCP",
        MetadataPolicy::PreserveExif => b"eXIf",
        MetadataPolicy::StripAll | MetadataPolicy::KeepAll => b"\0\0\0\0",
    };

    // Past the 8-byte PNG signature; a shorter input never reaches here, because it would
    // not have sniffed as a PNG.
    let mut kept_bytes = Vec::with_capacity(bytes.len());
    kept_bytes.extend_from_slice(bytes.get(..8)?);
    let mut offset = 8;
    while offset + 8 <= bytes.len() {
        let length = u32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?) as usize;
        let chunk_type: &[u8; 4] = bytes.get(offset + 4..offset + 8)?.try_into().ok()?;
        let end = offset.checked_add(12)?.checked_add(length)?;
        let chunk = bytes.get(offset..end)?;
        if chunk_type == kept || !METADATA_CHUNKS.contains(&chunk_type) {
            kept_bytes.extend_from_slice(chunk);
        }
        if chunk_type == b"IEND" {
            return Some(kept_bytes);
        }
        offset = end;
    }

    None
}

/// The WebP container with the metadata chunks the policy names removed, or `None` when
/// the file is not a WebP truss can rewrite.
///
/// Unlike PNG, whose ancillary chunk space is open-ended, a WebP carries metadata in three
/// chunks the container specification names: `ICCP`, `EXIF`, and `XMP `. Dropping the ones
/// the policy removes is therefore a decision about a closed set rather than about every
/// chunk an encoder might have written, which is why this rewrites the container where
/// `png_bytes_satisfying_metadata_policy` declines to.
///
/// The result is the input's own pixels, so it is far smaller than a re-encode: the lossless
/// WebP encoder reached through the `image` crate is a plain one, and a picture libwebp
/// compressed well comes back two and a half times its size.
fn webp_bytes_satisfying_metadata_policy(
    bytes: &[u8],
    metadata_policy: MetadataPolicy,
) -> Option<Vec<u8>> {
    const ICC_FLAG: u8 = 0x20;
    const EXIF_FLAG: u8 = 0x08;
    const XMP_FLAG: u8 = 0x04;

    if metadata_policy == MetadataPolicy::KeepAll {
        return Some(bytes.to_vec());
    }

    // Each entry is a chunk the policy may remove, paired with the VP8X flag that
    // advertises it, so the flags and the chunks cannot fall out of step.
    let removed: &[(&[u8; 4], u8)] = match metadata_policy {
        MetadataPolicy::PreserveIcc => &[(b"EXIF", EXIF_FLAG), (b"XMP ", XMP_FLAG)],
        MetadataPolicy::PreserveExif => &[(b"ICCP", ICC_FLAG), (b"XMP ", XMP_FLAG)],
        MetadataPolicy::StripAll => &[
            (b"ICCP", ICC_FLAG),
            (b"EXIF", EXIF_FLAG),
            (b"XMP ", XMP_FLAG),
        ],
        MetadataPolicy::KeepAll => &[],
    };

    let chunks = parse_webp_chunks(bytes).ok()?;
    let is_removed = |fourcc: &[u8; 4]| removed.iter().any(|(name, _)| *name == fourcc);
    if !chunks.iter().any(|chunk| is_removed(&chunk.fourcc)) {
        // Nothing to drop, so the file already satisfies the policy byte for byte.
        return Some(bytes.to_vec());
    }

    let mut body = Vec::with_capacity(bytes.len());
    for chunk in &chunks {
        if is_removed(&chunk.fourcc) {
            continue;
        }
        let payload = bytes.get(chunk.start..chunk.end)?;
        if &chunk.fourcc == b"VP8X" {
            // A VP8X that still advertises a chunk that is gone makes the file invalid.
            let mut vp8x = payload.to_vec();
            let flags = vp8x.first_mut()?;
            for (_, flag) in removed {
                *flags &= !flag;
            }
            push_webp_chunk(&mut body, b"VP8X", &vp8x);
            continue;
        }
        push_webp_chunk(&mut body, &chunk.fourcc, payload);
    }

    let riff_size = u32::try_from(body.len() + 4).ok()?;
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&body);
    Some(out)
}

/// The message for a lossless JPEG request that cannot be served as a passthrough.
///
/// The conditions behind the passthrough are independent, and reporting the category they
/// sit in rather than the one that fired sends readers looking for a flag they never
/// passed. Two of them get their own wording. A non-JPEG input is the one a caller hits
/// most, since converting into JPEG is the ordinary way to reach this command, and it is
/// not a transform at all: lossless JPEG optimization copies the input's coefficients, so
/// it needs coefficients to copy. An EXIF orientation is the other, because a phone photo
/// carries one.
fn lossless_jpeg_refusal(normalized: &NormalizedTransformRequest) -> String {
    if normalized.input.media_type != MediaType::Jpeg {
        return format!(
            "lossless JPEG optimization copies the input's own coefficients, so it needs a jpeg input; this one is {}. Convert with a re-encoding optimize mode instead",
            normalized.input.media_type.as_name()
        );
    }

    if normalized.options.auto_orient
        && !auto_orientation_is_noop(&normalized.input)
        && let Some(orientation) =
            crate::core::exif_orientation(normalized.input.media_type, &normalized.input.bytes)
    {
        return format!(
            "lossless JPEG optimization cannot apply the EXIF orientation ({orientation}) this file carries; keep the metadata to preserve the file's own orientation, or use a re-encoding optimize mode"
        );
    }

    "lossless JPEG optimization is only supported when no pixel transforms are applied".to_string()
}

/// The warning for an input whose EXIF orientation the output records nowhere.
///
/// With auto-orientation off the pixels stay as stored, and when the tag that said how to
/// display them is gone too, the output displays rotated. Each flag on its own is honest;
/// the combination is a rotation, and nothing else says so.
///
/// Whether the tag is gone is asked of the output bytes, not of the metadata policy. A
/// policy that keeps Exif keeps nothing from a container whose metadata is never read, and
/// keeps it nowhere in an output format that cannot carry it, and both used to pass for
/// retained; what the output actually says is the one answer that covers every pair.
fn dropped_orientation_warning(
    input: &Artifact,
    auto_orient: bool,
    output_orientation: Option<u16>,
) -> Option<TransformWarning> {
    if auto_orient || matches!(output_orientation, Some(2..=8)) {
        return None;
    }

    match crate::core::exif_orientation(input.media_type, &input.bytes) {
        Some(orientation @ 2..=8) => Some(TransformWarning::OrientationDropped { orientation }),
        _ => None,
    }
}

/// Reports whether auto-orientation would leave the pixels as they are stored.
///
/// A passthrough hands the input's own bytes back, which is only the same picture when
/// there is no orientation to apply.
fn auto_orientation_is_noop(input: &Artifact) -> bool {
    matches!(
        crate::core::exif_orientation(input.media_type, &input.bytes),
        None | Some(0 | 1)
    )
}

fn optimize_jpeg_bytes_losslessly(
    bytes: &[u8],
    metadata_policy: MetadataPolicy,
) -> Result<Vec<u8>, TransformError> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(TransformError::InvalidInput(
            "input is not a valid JPEG bitstream".to_string(),
        ));
    }

    let mut output = Vec::with_capacity(bytes.len());
    output.extend_from_slice(&bytes[..2]);

    let mut index = 2usize;
    while index + 1 < bytes.len() {
        if bytes[index] != 0xFF {
            return Err(TransformError::InvalidInput(
                "input is not a valid JPEG bitstream".to_string(),
            ));
        }

        let mut marker_index = index + 1;
        while marker_index < bytes.len() && bytes[marker_index] == 0xFF {
            marker_index += 1;
        }
        if marker_index >= bytes.len() {
            return Err(TransformError::InvalidInput(
                "input is not a valid JPEG bitstream".to_string(),
            ));
        }

        let marker = bytes[marker_index];
        index = marker_index + 1;

        match marker {
            0xD9 => {
                output.extend_from_slice(&[0xFF, marker]);
                return Ok(output);
            }
            0xDA => {
                let segment_end = jpeg_segment_end(bytes, index)?;
                if !bytes[segment_end..]
                    .windows(2)
                    .any(|window| window == [0xFF, 0xD9])
                {
                    return Err(TransformError::InvalidInput(
                        "input is not a valid JPEG bitstream".to_string(),
                    ));
                }
                output.extend_from_slice(&[0xFF, marker]);
                output.extend_from_slice(&bytes[index..segment_end]);
                output.extend_from_slice(&bytes[segment_end..]);
                return Ok(output);
            }
            0x01 | 0xD0..=0xD7 => {
                output.extend_from_slice(&[0xFF, marker]);
            }
            _ => {
                let segment_end = jpeg_segment_end(bytes, index)?;
                let payload = &bytes[index + 2..segment_end];
                if should_keep_jpeg_segment(marker, payload, metadata_policy) {
                    output.extend_from_slice(&[0xFF, marker]);
                    output.extend_from_slice(&bytes[index..segment_end]);
                }
                index = segment_end;
            }
        }
    }

    Err(TransformError::InvalidInput(
        "input is not a valid JPEG bitstream".to_string(),
    ))
}

fn jpeg_segment_end(bytes: &[u8], index: usize) -> Result<usize, TransformError> {
    if index + 2 > bytes.len() {
        return Err(TransformError::InvalidInput(
            "input is not a valid JPEG bitstream".to_string(),
        ));
    }
    let length = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
    if length < 2 {
        return Err(TransformError::InvalidInput(
            "input is not a valid JPEG bitstream".to_string(),
        ));
    }
    let end = index + length;
    if end > bytes.len() {
        return Err(TransformError::InvalidInput(
            "input is not a valid JPEG bitstream".to_string(),
        ));
    }
    Ok(end)
}

fn should_keep_jpeg_segment(marker: u8, payload: &[u8], metadata_policy: MetadataPolicy) -> bool {
    match marker {
        0xE0 | 0xEE => true,
        0xE1..=0xEF | 0xFE => match metadata_policy {
            MetadataPolicy::KeepAll => true,
            MetadataPolicy::PreserveIcc => marker == 0xE2 && payload.starts_with(b"ICC_PROFILE\0"),
            MetadataPolicy::PreserveExif => marker == 0xE1 && payload.starts_with(b"Exif\0\0"),
            MetadataPolicy::StripAll => false,
        },
        _ => true,
    }
}

struct EncodedOutput {
    bytes: Vec<u8>,
    used_lossy_webp: bool,
}

/// The wall clock a request's deadline is measured against.
#[derive(Clone, Copy)]
pub(crate) struct EncodeDeadline {
    start: Option<Instant>,
    deadline: Option<Duration>,
}

impl EncodeDeadline {
    /// Starts the clock, or leaves it unstarted when no deadline was asked for.
    pub(crate) fn starting(deadline: Option<Duration>) -> Self {
        Self {
            start: deadline.map(|_| Instant::now()),
            deadline,
        }
    }

    /// Fails when the elapsed time has passed the deadline by the end of `stage`.
    pub(crate) fn check(self, stage: &'static str) -> Result<(), TransformError> {
        if let (Some(start), Some(limit)) = (self.start, self.deadline) {
            check_deadline(start.elapsed(), limit, stage)?;
        }
        Ok(())
    }
}

fn encode_output(
    image: &DynamicImage,
    media_type: MediaType,
    options: &NormalizedTransformOptions,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
    warnings: &mut Vec<TransformWarning>,
) -> Result<EncodedOutput, TransformError> {
    match options.optimize {
        OptimizeMode::None => {
            encode_baseline_output(image, media_type, options.quality, retained_metadata)
        }
        OptimizeMode::Auto => encode_auto_output(
            image,
            media_type,
            options,
            retained_metadata,
            deadline,
            warnings,
        ),
        OptimizeMode::Lossless => {
            encode_lossless_optimized_output(image, media_type, retained_metadata, deadline)
        }
        OptimizeMode::Lossy => encode_lossy_optimized_output(
            image,
            media_type,
            options,
            retained_metadata,
            deadline,
            warnings,
        ),
    }
}

fn encode_auto_output(
    image: &DynamicImage,
    media_type: MediaType,
    options: &NormalizedTransformOptions,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
    warnings: &mut Vec<TransformWarning>,
) -> Result<EncodedOutput, TransformError> {
    let baseline = encode_baseline_output(image, media_type, options.quality, retained_metadata)?;
    deadline.check("encode auto baseline")?;

    // The attempt's warnings are about the attempt, so they are kept only if it is chosen.
    let mut attempt_warnings = Vec::new();
    let optimized = match media_type {
        MediaType::Png => encode_png_optimized(image, retained_metadata, deadline)?,
        MediaType::Jpeg | MediaType::Webp => {
            match encode_lossy_optimized_output(
                image,
                media_type,
                options,
                retained_metadata,
                deadline,
                &mut attempt_warnings,
            ) {
                Ok(output) => output,
                Err(TransformError::CapabilityMissing(_)) if media_type == MediaType::Webp => {
                    return Ok(baseline);
                }
                Err(error) => return Err(error),
            }
        }
        _ => return Ok(baseline),
    };

    // A target the caller named is a requirement, and the baseline never looked at it, so
    // the size comparison is only for the default target `auto` picks on its own. When the
    // baseline would have met the named target the search lands at or below its quality
    // and is no larger, so the comparison only ever changed the answer when the baseline
    // missed the target, which is exactly when it must not win.
    if options.target_quality.is_some() || optimized.bytes.len() < baseline.bytes.len() {
        warnings.append(&mut attempt_warnings);
        Ok(optimized)
    } else {
        Ok(baseline)
    }
}

fn encode_lossless_optimized_output(
    image: &DynamicImage,
    media_type: MediaType,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
) -> Result<EncodedOutput, TransformError> {
    match media_type {
        MediaType::Png => encode_png_optimized(image, retained_metadata, deadline),
        MediaType::Webp => {
            deadline.check("encode lossless webp")?;
            encode_webp_lossless(image, retained_metadata)
        }
        MediaType::Jpeg => Err(TransformError::CapabilityMissing(
            "lossless JPEG optimization is only supported when no pixel transforms are applied"
                .to_string(),
        )),
        _ => Err(TransformError::InvalidOptions(format!(
            "optimization is not supported for {} output",
            media_type.as_name()
        ))),
    }
}

fn encode_lossy_optimized_output(
    image: &DynamicImage,
    media_type: MediaType,
    options: &NormalizedTransformOptions,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
    warnings: &mut Vec<TransformWarning>,
) -> Result<EncodedOutput, TransformError> {
    let target = options.target_quality.or_else(|| {
        if options.quality.is_none() {
            default_lossy_target_quality(media_type)
        } else {
            None
        }
    });

    let max_quality = options.quality.unwrap_or(100);
    if let Some(target) = target {
        // A shortfall is worth a word only for a target the caller named: the default
        // `auto` aims at is a preference, not a promise the caller was given.
        let mut shortfall = Vec::new();
        let encoded = encode_lossy_with_target(
            image,
            media_type,
            target,
            max_quality,
            retained_metadata,
            deadline,
            &mut shortfall,
        )?;
        if options.target_quality.is_some() {
            warnings.append(&mut shortfall);
        }
        Ok(encoded)
    } else {
        let quality = options
            .quality
            .unwrap_or_else(|| default_lossy_quality(media_type));
        encode_lossy_with_quality(image, media_type, quality, retained_metadata, deadline)
    }
}

fn default_lossy_quality(media_type: MediaType) -> u8 {
    match media_type {
        MediaType::Jpeg => 76,
        MediaType::Webp => 75,
        _ => 80,
    }
}

/// What a quality search came to.
enum QualitySearch<T> {
    /// A probed quality reaches the target. Carries that quality's encode.
    Met { quality: u8, output: T },
    /// No probed quality reaches it. Carries the top of the range, which is the closest the
    /// search saw, and the score that encode reached.
    Shortfall { quality: u8, output: T, score: f32 },
}

/// Binary-searches `1..=max_quality` for the lowest quality whose score reaches `target`.
///
/// The search assumes the score rises with the quality setting. Encoders do not promise
/// that: rate control changes quantization as the setting moves, and a perceptual score
/// against the original can fall a little on the way up. Where it does, a quality that
/// reaches the target can sit between two probes and be missed, so what this returns is a
/// quality that reaches the target rather than the least one that would, and a
/// [`QualitySearch::Shortfall`] means no probed quality reached it rather than that none
/// exists.
///
/// Making the minimum a guarantee needs a scan, which costs an encode, a decode, and a
/// metric per step against this search's logarithmic handful, so the assumption is kept and
/// written down rather than paid off.
///
/// `probe` encodes at a quality and scores the result. The range is never empty: a
/// `max_quality` of zero is read as one, so a shortfall always carries an encode. When
/// nothing meets the target the search's last probe is the top of the range, which is why
/// the shortfall never needs an encode of its own.
fn search_quality_for_target<T, E>(
    target: TargetQuality,
    max_quality: u8,
    mut probe: impl FnMut(u8) -> Result<(T, f32), E>,
) -> Result<QualitySearch<T>, E> {
    let mut low = 1u8;
    let mut high = max_quality.max(1);
    let mut met: Option<(u8, T)> = None;
    let mut shortfall: Option<(u8, T, f32)> = None;

    while low <= high {
        let mid = low + (high - low) / 2;
        let (candidate, score) = probe(mid)?;

        if score >= target.value {
            met = Some((mid, candidate));
            if mid == 1 {
                break;
            }
            high = mid - 1;
        } else {
            shortfall = Some((mid, candidate, score));
            low = mid.saturating_add(1);
        }
    }

    if let Some((quality, output)) = met {
        return Ok(QualitySearch::Met { quality, output });
    }
    #[expect(
        clippy::expect_used,
        reason = "the range 1..=max(1) is never empty, so the loop probed at least once, and a probe that did not meet the target recorded a shortfall"
    )]
    let (quality, output, score) =
        shortfall.expect("a search that met nothing probed at least once and every probe failed");
    Ok(QualitySearch::Shortfall {
        quality,
        output,
        score,
    })
}

fn encode_lossy_with_target(
    image: &DynamicImage,
    media_type: MediaType,
    target: TargetQuality,
    max_quality: u8,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
    warnings: &mut Vec<TransformWarning>,
) -> Result<EncodedOutput, TransformError> {
    let search = search_quality_for_target(target, max_quality, |quality| {
        let candidate =
            encode_lossy_with_quality(image, media_type, quality, retained_metadata, deadline)?;
        deadline.check("encode lossy optimization candidate")?;
        let score =
            measure_quality_metric(image, &candidate.bytes, media_type, target.metric, deadline)?;
        deadline.check("measure lossy optimization quality")?;
        Ok::<_, TransformError>((candidate, score))
    })?;

    match search {
        QualitySearch::Met { quality, output } => {
            debug_assert!(
                (1..=max_quality.max(1)).contains(&quality),
                "the search answered with quality {quality}, outside 1..={}",
                max_quality.max(1)
            );
            Ok(output)
        }
        // Returning the closest encode silently would pass a shortfall off as an answer, so
        // the score that encode reached is reported alongside it.
        QualitySearch::Shortfall {
            quality,
            output,
            score,
        } => {
            warnings.push(TransformWarning::TargetQualityNotReached {
                target,
                achieved: score,
                quality,
            });
            Ok(output)
        }
    }
}

fn measure_quality_metric(
    reference: &DynamicImage,
    encoded_bytes: &[u8],
    media_type: MediaType,
    metric: QualityMetric,
    deadline: EncodeDeadline,
) -> Result<f32, TransformError> {
    let decoded = decode_encoded_output(encoded_bytes, media_type)?;
    deadline.check("decode lossy optimization candidate")?;
    match metric {
        QualityMetric::Ssim => compute_ssim(reference, &decoded, deadline),
        QualityMetric::Psnr => compute_psnr(reference, &decoded, deadline),
    }
}

fn decode_encoded_output(
    bytes: &[u8],
    media_type: MediaType,
) -> Result<DynamicImage, TransformError> {
    let artifact = sniff_artifact(RawArtifact::new(bytes.to_vec(), Some(media_type)))?;
    decode_input(&artifact)
}

fn compute_psnr(
    reference: &DynamicImage,
    candidate: &DynamicImage,
    deadline: EncodeDeadline,
) -> Result<f32, TransformError> {
    let lhs = reference.to_rgba8();
    let rhs = candidate.to_rgba8();
    if lhs.dimensions() != rhs.dimensions() {
        return Err(TransformError::EncodeFailed(
            "quality metric comparison produced mismatched dimensions".to_string(),
        ));
    }

    let mut squared_error = 0f64;
    for (index, (left, right)) in lhs.pixels().zip(rhs.pixels()).enumerate() {
        for (a, b) in left.0.iter().zip(right.0.iter()) {
            let delta = f64::from(*a) - f64::from(*b);
            squared_error += delta * delta;
        }
        if index.is_multiple_of(16_384) {
            deadline.check("measure lossy optimization psnr")?;
        }
    }

    let sample_count = f64::from(lhs.width()) * f64::from(lhs.height()) * 4.0;
    let mse = squared_error / sample_count.max(1.0);
    if mse == 0.0 {
        return Ok(f32::INFINITY);
    }

    Ok((10.0 * ((255.0f64 * 255.0) / mse).log10()) as f32)
}

fn compute_ssim(
    reference: &DynamicImage,
    candidate: &DynamicImage,
    deadline: EncodeDeadline,
) -> Result<f32, TransformError> {
    let lhs = reference.to_luma8();
    let rhs = candidate.to_luma8();
    if lhs.dimensions() != rhs.dimensions() {
        return Err(TransformError::EncodeFailed(
            "quality metric comparison produced mismatched dimensions".to_string(),
        ));
    }

    let sample_count = f64::from(lhs.width()) * f64::from(lhs.height());
    if sample_count <= 0.0 {
        return Ok(1.0);
    }

    let mut mean_x = 0f64;
    let mut mean_y = 0f64;
    for (index, (left, right)) in lhs.pixels().zip(rhs.pixels()).enumerate() {
        mean_x += f64::from(left.0[0]);
        mean_y += f64::from(right.0[0]);
        if index.is_multiple_of(16_384) {
            deadline.check("measure lossy optimization ssim mean")?;
        }
    }
    mean_x /= sample_count;
    mean_y /= sample_count;

    let mut variance_x = 0f64;
    let mut variance_y = 0f64;
    let mut covariance = 0f64;
    for (index, (left, right)) in lhs.pixels().zip(rhs.pixels()).enumerate() {
        let x = f64::from(left.0[0]) - mean_x;
        let y = f64::from(right.0[0]) - mean_y;
        variance_x += x * x;
        variance_y += y * y;
        covariance += x * y;
        if index.is_multiple_of(16_384) {
            deadline.check("measure lossy optimization ssim variance")?;
        }
    }
    variance_x /= sample_count;
    variance_y /= sample_count;
    covariance /= sample_count;

    let c1 = (0.01 * 255.0f64).powi(2);
    let c2 = (0.03 * 255.0f64).powi(2);
    let numerator = (2.0 * mean_x * mean_y + c1) * (2.0 * covariance + c2);
    let denominator = (mean_x.powi(2) + mean_y.powi(2) + c1) * (variance_x + variance_y + c2);

    if denominator == 0.0 {
        return Ok(1.0);
    }

    Ok((numerator / denominator).clamp(0.0, 1.0) as f32)
}

fn encode_baseline_output(
    image: &DynamicImage,
    media_type: MediaType,
    quality: Option<u8>,
    retained_metadata: Option<&RetainedMetadata>,
) -> Result<EncodedOutput, TransformError> {
    match media_type {
        MediaType::Jpeg => Ok(EncodedOutput {
            bytes: encode_jpeg(image, quality.unwrap_or(80), retained_metadata)?,
            used_lossy_webp: false,
        }),
        MediaType::Png => Ok(EncodedOutput {
            bytes: encode_png(
                image,
                retained_metadata,
                PngCompressionType::Default,
                PngFilterType::Adaptive,
            )?,
            used_lossy_webp: false,
        }),
        MediaType::Webp => {
            if let Some(quality) = quality {
                Ok(EncodedOutput {
                    bytes: encode_webp_lossy_bytes(image, quality)?,
                    used_lossy_webp: true,
                })
            } else {
                encode_webp_lossless(image, retained_metadata)
            }
        }
        MediaType::Bmp => Ok(EncodedOutput {
            bytes: encode_bmp(image)?,
            used_lossy_webp: false,
        }),
        MediaType::Tiff => Ok(EncodedOutput {
            bytes: encode_tiff(image, retained_metadata)?,
            used_lossy_webp: false,
        }),
        MediaType::Svg => Err(TransformError::EncodeFailed(
            "SVG encoding should be handled by transform_svg".into(),
        )),
        MediaType::Gif => Err(TransformError::EncodeFailed(
            "GIF output should be rejected before encoding".into(),
        )),
    }
}

fn encode_png_optimized(
    image: &DynamicImage,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
) -> Result<EncodedOutput, TransformError> {
    let strategies = [
        (PngCompressionType::Best, PngFilterType::Adaptive),
        (PngCompressionType::Best, PngFilterType::Paeth),
        (PngCompressionType::Best, PngFilterType::Sub),
        (PngCompressionType::Level(9), PngFilterType::Adaptive),
        (PngCompressionType::Level(9), PngFilterType::Paeth),
    ];

    let mut best = encode_png(
        image,
        retained_metadata,
        PngCompressionType::Default,
        PngFilterType::Adaptive,
    )?;
    deadline.check("encode png optimization baseline")?;
    for (compression, filter) in strategies {
        let candidate = encode_png(image, retained_metadata, compression, filter)?;
        deadline.check("encode png optimization candidate")?;
        if candidate.len() < best.len() {
            best = candidate;
        }
    }

    Ok(EncodedOutput {
        bytes: best,
        used_lossy_webp: false,
    })
}

fn encode_lossy_with_quality(
    image: &DynamicImage,
    media_type: MediaType,
    quality: u8,
    retained_metadata: Option<&RetainedMetadata>,
    deadline: EncodeDeadline,
) -> Result<EncodedOutput, TransformError> {
    match media_type {
        MediaType::Jpeg => {
            let bytes = encode_jpeg(image, quality, retained_metadata)?;
            deadline.check("encode lossy jpeg")?;
            Ok(EncodedOutput {
                bytes,
                used_lossy_webp: false,
            })
        }
        MediaType::Webp => {
            let bytes = encode_webp_lossy_bytes(image, quality)?;
            deadline.check("encode lossy webp")?;
            Ok(EncodedOutput {
                bytes,
                used_lossy_webp: true,
            })
        }
        _ => Err(TransformError::InvalidOptions(format!(
            "lossy optimization is not supported for {} output",
            media_type.as_name()
        ))),
    }
}

fn encode_jpeg(
    image: &DynamicImage,
    quality: u8,
    retained_metadata: Option<&RetainedMetadata>,
) -> Result<Vec<u8>, TransformError> {
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, quality);
    if let Some(retained_metadata) = retained_metadata {
        if let Some(icc_profile) = &retained_metadata.icc_profile {
            encoder
                .set_icc_profile(icc_profile.clone())
                .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
        }
        if let Some(exif) = &retained_metadata.exif_metadata {
            encoder
                .set_exif_metadata(exif.clone())
                .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
        }
    }
    let rgb = image.to_rgb8();
    encoder
        .write_image(&rgb, rgb.width(), rgb.height(), ColorType::Rgb8.into())
        .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
    Ok(bytes)
}

/// Returns `true` when any pixel of `image` is non-opaque.
///
/// A color model that carries an alpha channel does not imply the image uses it: decoders and
/// the padding helpers routinely widen opaque images to RGBA. Scanning the samples is what lets
/// the encoders drop an alpha channel that holds no information.
fn image_has_transparency(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageLumaA8(buffer) => buffer.pixels().any(|pixel| pixel[1] != u8::MAX),
        DynamicImage::ImageLumaA16(buffer) => buffer.pixels().any(|pixel| pixel[1] != u16::MAX),
        DynamicImage::ImageRgba8(buffer) => buffer.pixels().any(|pixel| pixel[3] != u8::MAX),
        DynamicImage::ImageRgba16(buffer) => buffer.pixels().any(|pixel| pixel[3] != u16::MAX),
        DynamicImage::ImageRgba32F(buffer) => buffer.pixels().any(|pixel| pixel[3] < 1.0),
        // Every other variant is alpha-less by construction.
        _ => false,
    }
}

/// The 8-bit sample buffer an encoder writes, narrowed to RGB when the image is fully opaque.
///
/// Encoding an opaque image as RGBA adds an alpha channel the input never had, which inflates
/// the output and breaks the expectation that a same-format pass preserves the color model
/// (<https://github.com/nao1215/truss/issues/253>). Dropping an all-opaque alpha channel is
/// pixel-lossless, so the narrower form is always safe.
enum EncodeSamples {
    Rgb(image::RgbImage),
    Rgba(RgbaImage),
}

impl EncodeSamples {
    fn from_image(image: &DynamicImage) -> Self {
        if image_has_transparency(image) {
            Self::Rgba(image.to_rgba8())
        } else {
            Self::Rgb(image.to_rgb8())
        }
    }

    fn color_type(&self) -> ColorType {
        match self {
            Self::Rgb(_) => ColorType::Rgb8,
            Self::Rgba(_) => ColorType::Rgba8,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Rgb(buffer) => buffer.as_raw(),
            Self::Rgba(buffer) => buffer.as_raw(),
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Rgb(buffer) => buffer.dimensions(),
            Self::Rgba(buffer) => buffer.dimensions(),
        }
    }
}

fn encode_png(
    image: &DynamicImage,
    retained_metadata: Option<&RetainedMetadata>,
    compression: PngCompressionType,
    filter: PngFilterType,
) -> Result<Vec<u8>, TransformError> {
    let mut bytes = Vec::new();
    let mut encoder = PngEncoder::new_with_quality(&mut bytes, compression, filter);
    if let Some(retained_metadata) = retained_metadata {
        if let Some(icc_profile) = &retained_metadata.icc_profile {
            encoder
                .set_icc_profile(icc_profile.clone())
                .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
        }
        if let Some(exif) = &retained_metadata.exif_metadata {
            encoder
                .set_exif_metadata(exif.clone())
                .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
        }
    }
    let samples = EncodeSamples::from_image(image);
    let (width, height) = samples.dimensions();
    encoder
        .write_image(
            samples.as_bytes(),
            width,
            height,
            samples.color_type().into(),
        )
        .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
    Ok(bytes)
}

fn encode_webp_lossless(
    image: &DynamicImage,
    retained_metadata: Option<&RetainedMetadata>,
) -> Result<EncodedOutput, TransformError> {
    let mut bytes = Vec::new();
    let samples = EncodeSamples::from_image(image);
    let mut encoder = WebPEncoder::new_lossless(&mut bytes);
    if let Some(retained_metadata) = retained_metadata {
        if let Some(icc_profile) = &retained_metadata.icc_profile {
            encoder
                .set_icc_profile(icc_profile.clone())
                .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
        }
        if let Some(exif) = &retained_metadata.exif_metadata {
            encoder
                .set_exif_metadata(exif.clone())
                .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
        }
    }
    let (width, height) = samples.dimensions();
    encoder
        .write_image(
            samples.as_bytes(),
            width,
            height,
            samples.color_type().into(),
        )
        .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;

    Ok(EncodedOutput {
        bytes,
        used_lossy_webp: false,
    })
}

fn encode_webp_lossy_bytes(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, TransformError> {
    #[cfg(feature = "webp-lossy")]
    {
        // Feeding libwebp an RGB buffer for an opaque image keeps the ALPH chunk out of the
        // container, so the output does not gain an alpha channel the input never had.
        let samples = EncodeSamples::from_image(image);
        let (width, height) = samples.dimensions();
        let lossy_encoder = match samples {
            EncodeSamples::Rgb(ref buffer) => {
                webp::Encoder::from_rgb(buffer.as_raw(), width, height)
            }
            EncodeSamples::Rgba(ref buffer) => {
                webp::Encoder::from_rgba(buffer.as_raw(), width, height)
            }
        };
        contain_codec_panic(
            || {
                TransformError::EncodeFailed(format!(
                    "the WebP encoder refused a {width}x{height} image"
                ))
            },
            || Ok(lossy_encoder.encode(f32::from(quality)).to_vec()),
        )
    }
    #[cfg(not(feature = "webp-lossy"))]
    {
        let _: (&DynamicImage, u8) = (image, quality);
        Err(TransformError::CapabilityMissing(
            "lossy WebP encoding is not enabled in this build".to_string(),
        ))
    }
}

fn encode_bmp(image: &DynamicImage) -> Result<Vec<u8>, TransformError> {
    let mut bytes = Vec::new();
    let samples = EncodeSamples::from_image(image);
    let (width, height) = samples.dimensions();
    image::codecs::bmp::BmpEncoder::new(&mut bytes)
        .write_image(
            samples.as_bytes(),
            width,
            height,
            samples.color_type().into(),
        )
        .map_err(|error: image::ImageError| TransformError::EncodeFailed(error.to_string()))?;
    Ok(bytes)
}

/// Encodes a TIFF, with the ICC profile the policy kept.
///
/// TIFF defines an `ICCProfile` directory entry and the encoder writes one, which makes it the
/// one kind of metadata a TIFF output carries. EXIF is a different question here than in the
/// other containers: a TIFF's metadata is its own directory rather than a block that can be
/// lifted out of one file and put into another, and the encoder offers no way to write one.
fn encode_tiff(
    image: &DynamicImage,
    retained_metadata: Option<&RetainedMetadata>,
) -> Result<Vec<u8>, TransformError> {
    let samples = EncodeSamples::from_image(image);
    let (width, height) = samples.dimensions();
    let mut cursor = Cursor::new(Vec::new());
    let mut encoder = image::codecs::tiff::TiffEncoder::new(&mut cursor);
    if let Some(icc_profile) = retained_metadata.and_then(|metadata| metadata.icc_profile.as_ref())
    {
        encoder
            .set_icc_profile(icc_profile.clone())
            .map_err(|error| TransformError::EncodeFailed(error.to_string()))?;
    }
    encoder
        .write_image(
            samples.as_bytes(),
            width,
            height,
            samples.color_type().into(),
        )
        .map_err(|error: image::ImageError| TransformError::EncodeFailed(error.to_string()))?;
    Ok(cursor.into_inner())
}

/// A parsed RIFF chunk of a WebP container: its four-character code and payload range.
struct WebpChunk {
    fourcc: [u8; 4],
    start: usize,
    end: usize,
}

/// Splits a WebP container into its RIFF chunks.
fn parse_webp_chunks(encoded: &[u8]) -> Result<Vec<WebpChunk>, TransformError> {
    if encoded.len() < 12 || &encoded[0..4] != b"RIFF" || &encoded[8..12] != b"WEBP" {
        return Err(TransformError::EncodeFailed(
            "cannot inject metadata: output is not a valid WebP container".into(),
        ));
    }

    let mut chunks = Vec::new();
    let mut offset = 12;
    while offset + 8 <= encoded.len() {
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(&encoded[offset..offset + 4]);
        let size = u32::from_le_bytes([
            encoded[offset + 4],
            encoded[offset + 5],
            encoded[offset + 6],
            encoded[offset + 7],
        ]) as usize;
        let start = offset + 8;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= encoded.len())
            .ok_or_else(|| {
                TransformError::EncodeFailed(
                    "cannot inject metadata: WebP chunk exceeds file".into(),
                )
            })?;
        chunks.push(WebpChunk { fourcc, start, end });
        // Chunk payloads are padded to an even length.
        offset = end + (size % 2);
    }

    Ok(chunks)
}

/// Reads the canvas size and alpha flag a `VP8X` chunk must advertise.
///
/// A simple-format container carries them in the bitstream header instead, so they are read
/// from the `VP8 ` (lossy) or `VP8L` (lossless) chunk when no `VP8X` is present.
fn webp_canvas_info(
    encoded: &[u8],
    chunks: &[WebpChunk],
) -> Result<(u32, u32, bool), TransformError> {
    for chunk in chunks {
        let data = &encoded[chunk.start..chunk.end];
        match &chunk.fourcc {
            b"VP8 " if data.len() >= 10 && data[3..6] == [0x9D, 0x01, 0x2A] => {
                let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3FFF);
                let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3FFF);
                return Ok((width, height, false));
            }
            b"VP8L" if data.len() >= 5 && data[0] == 0x2F => {
                let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                let width = (bits & 0x3FFF) + 1;
                let height = ((bits >> 14) & 0x3FFF) + 1;
                return Ok((width, height, (bits >> 28) & 1 != 0));
            }
            _ => {}
        }
    }

    Err(TransformError::EncodeFailed(
        "cannot inject metadata: WebP container has no image chunk".into(),
    ))
}

/// Appends one RIFF chunk, padding the payload to an even length.
fn push_webp_chunk(out: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(fourcc);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if !payload.len().is_multiple_of(2) {
        out.push(0);
    }
}

/// Rewrites a WebP container so it carries the given ICC profile, EXIF, and XMP payloads.
///
/// libwebp emits a bare `RIFF....WEBPVP8 ` container for lossy output and has no API for
/// embedding metadata, which is why lossy WebP used to reject any retained metadata outright
/// (<https://github.com/nao1215/truss/issues/279>). The WebP container spec allows `ICCP`,
/// `EXIF`, and `XMP ` chunks alongside a lossy `VP8 ` bitstream as long as the file is in the
/// extended format, so a `VP8X` chunk is prepended when one is not already present and the
/// chunks are written in the order the spec mandates:
///
/// ```text
/// VP8X [ICCP] [ALPH] VP8 |VP8L [EXIF] [XMP ]
/// ```
///
/// Payloads that are already present in the container are left untouched, so calling this on
/// output from the `image` crate's lossless encoder (which writes `ICCP`/`EXIF` itself) only
/// adds what is missing.
fn inject_webp_metadata(
    encoded: &[u8],
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
    xmp: Option<&[u8]>,
) -> Result<Vec<u8>, TransformError> {
    const ICC_FLAG: u8 = 0x20;
    const ALPHA_FLAG: u8 = 0x10;
    const EXIF_FLAG: u8 = 0x08;
    const XMP_FLAG: u8 = 0x04;

    if icc.is_none() && exif.is_none() && xmp.is_none() {
        return Ok(encoded.to_vec());
    }

    let chunks = parse_webp_chunks(encoded)?;
    let existing = |fourcc: &[u8; 4]| chunks.iter().any(|chunk| &chunk.fourcc == fourcc);

    // Only add what the container does not already carry.
    let icc = icc.filter(|_| !existing(b"ICCP"));
    let exif = exif.filter(|_| !existing(b"EXIF"));
    let xmp = xmp.filter(|_| !existing(b"XMP "));
    if icc.is_none() && exif.is_none() && xmp.is_none() {
        return Ok(encoded.to_vec());
    }

    let mut vp8x = match chunks.iter().find(|chunk| &chunk.fourcc == b"VP8X") {
        Some(chunk) if chunk.end - chunk.start >= 10 => {
            encoded[chunk.start..chunk.start + 10].to_vec()
        }
        _ => {
            let (width, height, has_alpha) = webp_canvas_info(encoded, &chunks)?;
            if width == 0 || height == 0 || width > 1 << 24 || height > 1 << 24 {
                return Err(TransformError::EncodeFailed(
                    "cannot inject metadata: WebP canvas size is out of range".into(),
                ));
            }
            let mut payload = vec![0u8; 10];
            if has_alpha || existing(b"ALPH") {
                payload[0] |= ALPHA_FLAG;
            }
            payload[4..7].copy_from_slice(&(width - 1).to_le_bytes()[..3]);
            payload[7..10].copy_from_slice(&(height - 1).to_le_bytes()[..3]);
            payload
        }
    };

    if icc.is_some() {
        vp8x[0] |= ICC_FLAG;
    }
    if exif.is_some() {
        vp8x[0] |= EXIF_FLAG;
    }
    if xmp.is_some() {
        vp8x[0] |= XMP_FLAG;
    }

    // Re-emits a metadata chunk the container already had, since the new payloads were
    // filtered out for exactly those four-character codes.
    let push_existing = |body: &mut Vec<u8>, fourcc: &[u8; 4]| {
        if let Some(chunk) = chunks.iter().find(|chunk| &chunk.fourcc == fourcc) {
            push_webp_chunk(body, fourcc, &encoded[chunk.start..chunk.end]);
        }
    };

    let mut body = Vec::with_capacity(encoded.len() + 64);
    push_webp_chunk(&mut body, b"VP8X", &vp8x);
    match icc {
        Some(icc) => push_webp_chunk(&mut body, b"ICCP", icc),
        None => push_existing(&mut body, b"ICCP"),
    }
    for chunk in &chunks {
        // VP8X was rewritten above; metadata chunks are placed around the bitstream.
        if matches!(&chunk.fourcc, b"VP8X" | b"ICCP" | b"EXIF" | b"XMP ") {
            continue;
        }
        push_webp_chunk(&mut body, &chunk.fourcc, &encoded[chunk.start..chunk.end]);
    }
    match exif {
        Some(exif) => push_webp_chunk(&mut body, b"EXIF", exif),
        None => push_existing(&mut body, b"EXIF"),
    }
    match xmp {
        Some(xmp) => push_webp_chunk(&mut body, b"XMP ", xmp),
        None => push_existing(&mut body, b"XMP "),
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "a `TryFromIntError` says only that the value is out of range, and the message says which limit it broke"
    )]
    let riff_size = u32::try_from(body.len() + 4).map_err(|_| {
        TransformError::EncodeFailed("cannot inject metadata: WebP output exceeds 4GB".into())
    })?;
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&body);
    Ok(out)
}

/// Injects metadata into encoded image bytes for formats that support post-encode
/// byte-level insertion. Returns the (possibly modified) bytes and removes successfully
/// injected metadata kinds from the warning list.
///
/// `lossy_webp` says whether the bytes came out of libwebp, which embeds nothing at all —
/// the lossless WebP encoder writes ICCP and EXIF itself, so only XMP is added there.
///
/// Injection failures (e.g. oversized payloads) are silently ignored — the original
/// encoded bytes are returned unchanged and any pre-inserted `MetadataDropped` warning
/// remains in place. This is intentional: metadata injection is best-effort.
fn inject_metadata(
    mut encoded: Vec<u8>,
    format: MediaType,
    metadata: &RetainedMetadata,
    lossy_webp: bool,
    warnings: &mut Vec<TransformWarning>,
) -> Vec<u8> {
    match format {
        MediaType::Jpeg => {
            // IPTC APP13 first (inserted after SOI), then XMP APP1 (inserted after SOI).
            // Because each insertion goes right after SOI, the final order is:
            // SOI → XMP APP1 → IPTC APP13 → (EXIF APP1 from encoder) → rest
            if let Some(iptc) = &metadata.iptc_metadata
                && let Ok(result) = inject_jpeg_iptc(&encoded, iptc)
            {
                encoded = result;
                warnings.retain(|w| {
                    !matches!(w, TransformWarning::MetadataDropped(MetadataKind::Iptc))
                });
            }
            if let Some(xmp) = &metadata.xmp_metadata
                && let Ok(result) = inject_jpeg_xmp(&encoded, xmp)
            {
                encoded = result;
                warnings
                    .retain(|w| !matches!(w, TransformWarning::MetadataDropped(MetadataKind::Xmp)));
            }
        }
        MediaType::Png => {
            if let Some(xmp) = &metadata.xmp_metadata
                && let Ok(result) = inject_png_xmp(&encoded, xmp)
            {
                encoded = result;
                warnings
                    .retain(|w| !matches!(w, TransformWarning::MetadataDropped(MetadataKind::Xmp)));
            }
            // IPTC has no standard embedding in PNG; warning remains.
        }
        MediaType::Webp => {
            // The lossless encoder writes ICCP/EXIF itself, so only XMP is missing there.
            // Lossy output comes straight out of libwebp with no metadata chunks at all.
            let (icc, exif) = if lossy_webp {
                (
                    metadata.icc_profile.as_deref(),
                    metadata.exif_metadata.as_deref(),
                )
            } else {
                (None, None)
            };
            if let Ok(result) =
                inject_webp_metadata(&encoded, icc, exif, metadata.xmp_metadata.as_deref())
            {
                encoded = result;
                warnings
                    .retain(|w| !matches!(w, TransformWarning::MetadataDropped(MetadataKind::Xmp)));
            } else {
                // The container could not be rewritten: report what did not survive.
                if icc.is_some() {
                    warnings.push(TransformWarning::MetadataDropped(MetadataKind::Icc));
                }
                if exif.is_some() {
                    warnings.push(TransformWarning::MetadataDropped(MetadataKind::Exif));
                }
            }
            // IPTC has no standard embedding in WebP; warning remains.
        }
        _ => {
            // Nothing is injected after the encode for the other formats: TIFF writes its
            // profile in the encoder, and BMP carries no metadata.
        }
    }

    encoded
}

/// Inserts an XMP APP1 segment into a JPEG byte stream immediately after the SOI marker.
///
/// The XMP APP1 segment uses the namespace `http://ns.adobe.com/xap/1.0/\0` followed
/// by the raw XMP payload. Extended XMP (payloads exceeding the 64KB APP segment limit)
/// is not supported and returns an error.
fn inject_jpeg_xmp(encoded: &[u8], xmp: &[u8]) -> Result<Vec<u8>, TransformError> {
    const XMP_NAMESPACE: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

    if encoded.len() < 2 || encoded[0] != 0xFF || encoded[1] != 0xD8 {
        return Err(TransformError::EncodeFailed(
            "cannot inject XMP: output is not a valid JPEG".into(),
        ));
    }

    let data_len = XMP_NAMESPACE.len() + xmp.len();
    #[expect(
        clippy::map_err_ignore,
        reason = "a `TryFromIntError` says only that the value is out of range, and the message says which limit it broke"
    )]
    let segment_len = u16::try_from(data_len + 2).map_err(|_| {
        TransformError::EncodeFailed(
            "XMP payload exceeds the JPEG APP1 segment size limit (64KB)".into(),
        )
    })?;
    let mut result = Vec::with_capacity(encoded.len() + 4 + data_len);
    result.extend_from_slice(&encoded[..2]); // SOI
    result.push(0xFF);
    result.push(0xE1); // APP1 marker
    result.extend_from_slice(&segment_len.to_be_bytes());
    result.extend_from_slice(XMP_NAMESPACE);
    result.extend_from_slice(xmp);
    result.extend_from_slice(&encoded[2..]); // rest of JPEG
    Ok(result)
}

/// Inserts an IPTC APP13 segment into a JPEG byte stream immediately after the SOI marker.
///
/// The IPTC data is wrapped in a Photoshop 3.0 Image Resource Block (8BIM) with
/// resource type 0x0404 (IPTC-NAA record). This structure is required for IPTC readers
/// to correctly parse the embedded data.
fn inject_jpeg_iptc(encoded: &[u8], iptc: &[u8]) -> Result<Vec<u8>, TransformError> {
    const PHOTOSHOP_NAMESPACE: &[u8] = b"Photoshop 3.0\0";
    const BIM_SIGNATURE: &[u8] = b"8BIM";
    const IPTC_RESOURCE_TYPE: u16 = 0x0404;

    if encoded.len() < 2 || encoded[0] != 0xFF || encoded[1] != 0xD8 {
        return Err(TransformError::EncodeFailed(
            "cannot inject IPTC: output is not a valid JPEG".into(),
        ));
    }

    // Build the 8BIM resource block:
    // "8BIM" (4) + resource_type (2) + pascal_string_len (1, value 0) + padding (1)
    // + data_size (4) + iptc_data + optional padding byte
    let resource_header_len = BIM_SIGNATURE.len() + 2 + 1 + 1 + 4; // 12 bytes
    let iptc_padded_len = if iptc.len().is_multiple_of(2) {
        iptc.len()
    } else {
        iptc.len() + 1
    };
    let resource_block_len = resource_header_len + iptc_padded_len;

    let data_len = PHOTOSHOP_NAMESPACE.len() + resource_block_len;
    #[expect(
        clippy::map_err_ignore,
        reason = "a `TryFromIntError` says only that the value is out of range, and the message says which limit it broke"
    )]
    let segment_len = u16::try_from(data_len + 2).map_err(|_| {
        TransformError::EncodeFailed(
            "IPTC payload exceeds the JPEG APP13 segment size limit (64KB)".into(),
        )
    })?;
    let mut result = Vec::with_capacity(encoded.len() + 4 + data_len);
    result.extend_from_slice(&encoded[..2]); // SOI
    result.push(0xFF);
    result.push(0xED); // APP13 marker
    result.extend_from_slice(&segment_len.to_be_bytes());
    result.extend_from_slice(PHOTOSHOP_NAMESPACE);
    // 8BIM resource block
    result.extend_from_slice(BIM_SIGNATURE);
    result.extend_from_slice(&IPTC_RESOURCE_TYPE.to_be_bytes());
    result.push(0x00); // Pascal string length (empty name)
    result.push(0x00); // Padding to even boundary
    result.extend_from_slice(&(iptc.len() as u32).to_be_bytes());
    result.extend_from_slice(iptc);
    if !iptc.len().is_multiple_of(2) {
        result.push(0x00); // Pad data to even length
    }
    result.extend_from_slice(&encoded[2..]); // rest of JPEG
    Ok(result)
}

/// Inserts an XMP iTXt chunk into a PNG byte stream after the IHDR chunk.
///
/// The iTXt chunk uses the keyword `XML:com.adobe.xmp` as specified by the XMP standard
/// for PNG embedding. The chunk includes a proper CRC-32 computed over the chunk type
/// and data as required by the PNG specification.
///
/// IPTC has no standard PNG embedding mechanism, so only XMP is supported.
fn inject_png_xmp(encoded: &[u8], xmp: &[u8]) -> Result<Vec<u8>, TransformError> {
    const PNG_SIGNATURE: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    const ITXT_TYPE: &[u8] = b"iTXt";
    const XMP_KEYWORD: &[u8] = b"XML:com.adobe.xmp";

    if encoded.len() < 8 || &encoded[..8] != PNG_SIGNATURE {
        return Err(TransformError::EncodeFailed(
            "cannot inject XMP: output is not a valid PNG".into(),
        ));
    }

    // Find the end of the IHDR chunk to insert after it.
    // PNG structure: 8-byte signature, then chunks of (4-byte length, 4-byte type, data, 4-byte CRC).
    if encoded.len() < 8 + 4 + 4 {
        return Err(TransformError::EncodeFailed(
            "cannot inject XMP: PNG is too short to contain IHDR".into(),
        ));
    }
    let ihdr_data_len =
        u32::from_be_bytes([encoded[8], encoded[9], encoded[10], encoded[11]]) as usize;
    let ihdr_end = 8 + 4 + 4 + ihdr_data_len + 4; // signature + length + type + data + CRC
    if encoded.len() < ihdr_end {
        return Err(TransformError::EncodeFailed(
            "cannot inject XMP: PNG IHDR chunk is truncated".into(),
        ));
    }

    // Build the iTXt chunk data:
    // keyword (null-terminated) + compression_flag (0) + compression_method (0)
    // + language_tag (empty, null-terminated) + translated_keyword (empty, null-terminated)
    // + text (XMP payload)
    let mut chunk_data = Vec::with_capacity(XMP_KEYWORD.len() + 5 + xmp.len());
    chunk_data.extend_from_slice(XMP_KEYWORD);
    chunk_data.push(0x00); // Null terminator for keyword
    chunk_data.push(0x00); // Compression flag (uncompressed)
    chunk_data.push(0x00); // Compression method
    chunk_data.push(0x00); // Language tag (empty, null-terminated)
    chunk_data.push(0x00); // Translated keyword (empty, null-terminated)
    chunk_data.extend_from_slice(xmp);

    let chunk_data_len = chunk_data.len() as u32;

    // Compute CRC-32 over chunk type + chunk data
    let mut crc_input = Vec::with_capacity(4 + chunk_data.len());
    crc_input.extend_from_slice(ITXT_TYPE);
    crc_input.extend_from_slice(&chunk_data);
    let crc = png_crc32(&crc_input);

    // Assemble the full chunk: length + type + data + CRC
    let chunk_total = 4 + 4 + chunk_data.len() + 4;
    let mut result = Vec::with_capacity(encoded.len() + chunk_total);
    result.extend_from_slice(&encoded[..ihdr_end]); // signature + IHDR
    result.extend_from_slice(&chunk_data_len.to_be_bytes());
    result.extend_from_slice(ITXT_TYPE);
    result.extend_from_slice(&chunk_data);
    result.extend_from_slice(&crc.to_be_bytes());
    result.extend_from_slice(&encoded[ihdr_end..]); // remaining chunks
    Ok(result)
}

/// Computes the CRC-32 used by the PNG specification (ISO 3309 / ITU-T V.42).
fn png_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFF_FFFF
}

#[derive(Debug, Default)]
struct RetainedMetadata {
    exif_metadata: Option<Vec<u8>>,
    icc_profile: Option<Vec<u8>>,
    xmp_metadata: Option<Vec<u8>>,
    iptc_metadata: Option<Vec<u8>>,
}

impl RetainedMetadata {
    fn is_empty(&self) -> bool {
        self.exif_metadata.is_none()
            && self.icc_profile.is_none()
            && self.xmp_metadata.is_none()
            && self.iptc_metadata.is_none()
    }

    fn retain_exif_only(mut self) -> Self {
        self.icc_profile = None;
        self.xmp_metadata = None;
        self.iptc_metadata = None;
        self
    }

    fn retain_icc_only(mut self) -> Self {
        self.exif_metadata = None;
        self.xmp_metadata = None;
        self.iptc_metadata = None;
        self
    }

    /// Retains metadata the output format can carry, and names what it could not.
    ///
    /// - JPEG: EXIF, ICC, XMP (APP1 injection), IPTC (APP13 injection)
    /// - PNG: EXIF, ICC, XMP (iTXt injection). IPTC has no standard PNG embedding.
    /// - WebP: EXIF, ICC, XMP in RIFF chunks. IPTC has no WebP container chunk.
    /// - TIFF: ICC as the directory entry the format defines for it. Its EXIF is its own
    ///   directory rather than a block that travels, so nothing carries that.
    /// - BMP: no path for any of the four.
    ///
    /// A kind that was there and cannot travel is returned rather than dropped in silence:
    /// the caller turns each into a `MetadataDropped` warning, which is what the caller of
    /// truss reads to learn that the file it asked for is not quite what it got.
    fn retain_supported(mut self, output_format: MediaType) -> (Self, Vec<MetadataKind>) {
        let (exif, icc, xmp, iptc) = match output_format {
            MediaType::Jpeg => (true, true, true, true),
            MediaType::Png | MediaType::Webp => (true, true, true, false),
            // TIFF defines a directory entry for a profile and the encoder writes one; its
            // metadata is otherwise its own directory rather than a block that travels.
            MediaType::Tiff => (false, true, false, false),
            _ => (false, false, false, false),
        };

        let mut dropped = Vec::new();
        if !exif && self.exif_metadata.take().is_some() {
            dropped.push(MetadataKind::Exif);
        }
        if !icc && self.icc_profile.take().is_some() {
            dropped.push(MetadataKind::Icc);
        }
        if !xmp && self.xmp_metadata.take().is_some() {
            dropped.push(MetadataKind::Xmp);
        }
        if !iptc && self.iptc_metadata.take().is_some() {
            dropped.push(MetadataKind::Iptc);
        }
        (self, dropped)
    }
}

fn extract_retained_metadata(
    input: &Artifact,
    metadata_policy: MetadataPolicy,
    auto_orient: bool,
    output_format: MediaType,
) -> Result<(Option<RetainedMetadata>, Vec<TransformWarning>), TransformError> {
    let mut warnings = Vec::new();

    if matches!(metadata_policy, MetadataPolicy::StripAll) {
        return Ok((None, warnings));
    }

    let mut metadata = read_input_metadata(input)?;
    // The pixels have been turned, so a retained tag would turn them again in the viewer.
    if let Some(exif_chunk) = metadata.exif_metadata.as_mut()
        && auto_orient
    {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the call is made for its side effect of resetting the tag; the orientation it returns is the one the pixels were already turned by, and `None` means there was no valid tag to reset"
        )]
        let _: Option<Orientation> = Orientation::remove_from_exif_chunk(exif_chunk);
    }

    // The policy narrows the metadata to what the caller asked to keep; the format then
    // narrows it to what it can carry. Only the second step loses something the caller
    // wanted, so only it reports. Metadata that can be injected post-encode has its
    // warning removed later by inject_metadata on success.
    let metadata = match metadata_policy {
        MetadataPolicy::StripAll => return Ok((None, warnings)),
        MetadataPolicy::PreserveIcc => metadata.retain_icc_only(),
        MetadataPolicy::PreserveExif => metadata.retain_exif_only(),
        MetadataPolicy::KeepAll => metadata,
    };
    let (metadata, dropped) = metadata.retain_supported(output_format);
    warnings.extend(dropped.into_iter().map(TransformWarning::MetadataDropped));

    if metadata.is_empty() {
        return Ok((None, warnings));
    }

    Ok((Some(metadata), warnings))
}

/// Collects the metadata a decoder carries: EXIF, ICC, XMP, and IPTC.
///
/// The four reads are the same for every container, so the format only decides which decoder
/// to open. A failure here is a decode failure, not a metadata failure: the bytes claimed to
/// be this format and were not.
fn retained_metadata<D: ImageDecoder>(
    mut decoder: D,
    media_type: MediaType,
) -> Result<RetainedMetadata, TransformError> {
    let decode_failed = |error: image::ImageError| decode_failure(media_type, &error);
    Ok(RetainedMetadata {
        exif_metadata: decoder.exif_metadata().map_err(decode_failed)?,
        icc_profile: decoder.icc_profile().map_err(decode_failed)?,
        xmp_metadata: decoder.xmp_metadata().map_err(decode_failed)?,
        iptc_metadata: decoder.iptc_metadata().map_err(decode_failed)?,
    })
}

/// Reads the metadata truss can carry from one format to another.
///
/// Every format with something to read goes through a decoder, which answers for the four
/// kinds and reports `None` for the ones it has no place for: JPEG, PNG and WebP carry all
/// four between them, and TIFF and GIF carry a profile and XMP. SVG is text and BMP exposes nothing, which is why those two read nothing rather than being
/// unfinished.
fn read_input_metadata(input: &Artifact) -> Result<RetainedMetadata, TransformError> {
    let bytes = Cursor::new(&input.bytes);
    let media_type = input.media_type;
    let open_failed = |error: image::ImageError| decode_failure(media_type, &error);
    match media_type {
        MediaType::Jpeg => {
            retained_metadata(JpegDecoder::new(bytes).map_err(open_failed)?, media_type)
        }
        MediaType::Png => {
            retained_metadata(PngDecoder::new(bytes).map_err(open_failed)?, media_type)
        }
        MediaType::Webp => {
            retained_metadata(WebPDecoder::new(bytes).map_err(open_failed)?, media_type)
        }
        // Neither decoder offers EXIF, XMP or IPTC, and the trait's defaults answer `None`
        // for those, so what these two arms carry over is the ICC profile: the `IccProfile`
        // tag of a TIFF's directory and the colour profile extension of a GIF. Reading
        // nothing at all meant a profile that could not travel was not even reported as
        // dropped, which is the one loss a caller cannot detect.
        MediaType::Tiff => {
            retained_metadata(TiffDecoder::new(bytes).map_err(open_failed)?, media_type)
        }
        MediaType::Gif => {
            retained_metadata(GifDecoder::new(bytes).map_err(open_failed)?, media_type)
        }
        // SVG is text and carries none of the four, and the `image` crate's BMP decoder
        // exposes nothing, so there is nothing here to read rather than nothing read.
        MediaType::Svg | MediaType::Bmp => Ok(RetainedMetadata::default()),
    }
}

/// Reports whether an encoded file in this format can carry an alpha channel at all.
///
/// This is a property of the format, not of the image: it answers whether transparency
/// survives the encode, which is what decides whether the pixels have to be composited
/// against a background first.
pub(crate) const fn format_carries_alpha(media_type: MediaType) -> bool {
    !matches!(media_type, MediaType::Jpeg)
}

/// Reports whether the encoded output carries an alpha channel.
///
/// This mirrors the choice [`EncodeSamples::from_image`] makes, so the metadata reported by
/// `convert` matches what `inspect` reads back from the encoded file.
fn output_has_alpha(image: &DynamicImage, media_type: MediaType) -> bool {
    format_carries_alpha(media_type) && image_has_transparency(image)
}

/// Composites onto the background color when the output format cannot carry alpha.
///
/// Dropping the alpha channel keeps the color samples untouched, so a half-transparent red
/// encodes as a fully saturated red and a fully transparent pixel encodes as whatever color
/// sat under the zero alpha, which is usually black. Compositing first is also what makes a
/// direct conversion agree with one that pads: `pad_to_box` already resolves transparency
/// against this same background on its way through.
///
/// The background defaults to white for the formats that cannot carry alpha, which is
/// [`background_pixel`]'s rule.
pub(crate) fn flatten_for_opaque_output(
    image: DynamicImage,
    background: Option<Rgba8>,
    output_format: MediaType,
) -> DynamicImage {
    if format_carries_alpha(output_format) || !image_has_transparency(&image) {
        return image;
    }

    // Composited in place rather than onto a second canvas: `into_rgba8` reuses the buffer
    // when the image is already RGBA8, which is what a decoded image with alpha always is,
    // so the flattening costs one pass rather than an allocation and a copy as well.
    let fill = background_pixel(background, output_format);
    let mut buffer = image.into_rgba8();
    for pixel in buffer.pixels_mut() {
        // The two ends are what `Pixel::blend` short-circuits to, written out here so the
        // usual image — opaque almost everywhere, transparent in a corner — pays nothing
        // for the general case. Only partial alpha reaches the blend itself.
        match pixel.0[3] {
            0 => *pixel = fill,
            u8::MAX => {}
            _ => {
                let mut composited = fill;
                composited.blend(pixel);
                *pixel = composited;
            }
        }
    }
    DynamicImage::ImageRgba8(buffer)
}

#[cfg(test)]
mod target_quality_search_tests {
    //! The quality search, driven over a score table instead of an encoder.
    //!
    //! An encoder's rate control decides the curve, so an assertion against a real image is
    //! an assertion about a libwebp version rather than about truss. These drive
    //! [`super::search_quality_for_target`] with the shapes a curve takes, which is what the
    //! search's behaviour actually depends on.
    use super::{QualitySearch, search_quality_for_target};
    use crate::core::{QualityMetric, TargetQuality};
    use std::cell::RefCell;

    fn target(value: f32) -> TargetQuality {
        TargetQuality {
            metric: QualityMetric::Ssim,
            value,
        }
    }

    /// Runs the search over a fixed score table, returning the outcome and the probe path.
    fn run(value: f32, max_quality: u8, scores: &[f32]) -> (QualitySearch<u8>, Vec<u8>) {
        let probed = RefCell::new(Vec::new());
        let outcome = search_quality_for_target(target(value), max_quality, |quality| {
            probed.borrow_mut().push(quality);
            Ok::<_, std::convert::Infallible>((quality, scores[usize::from(quality) - 1]))
        })
        .expect("scoring cannot fail");
        (outcome, probed.into_inner())
    }

    fn rising() -> Vec<f32> {
        (1..=100u8).map(|q| f32::from(q) / 100.0).collect()
    }

    /// The guarantee that survives: on a curve that rises with the setting, the search
    /// returns the lowest quality that reaches the target.
    #[test]
    fn a_rising_curve_gives_the_lowest_quality_that_reaches_the_target() {
        let scores = rising();
        for wanted in [1u8, 2, 37, 99, 100] {
            let (outcome, _) = run(f32::from(wanted) / 100.0, 100, &scores);
            match outcome {
                QualitySearch::Met { quality, output } => {
                    assert_eq!(quality, wanted, "a rising curve hides no lower quality");
                    assert_eq!(output, wanted, "the encode returned is the one probed");
                }
                QualitySearch::Shortfall { .. } => {
                    panic!("quality {wanted} reaches the target on a rising curve")
                }
            }
        }
    }

    /// The measured shape of a WebP SSIM curve near its top: the maximum sits at 98 and the
    /// two settings above it fall back below it. The search probes 50, 75, 88, 94, 97, 99,
    /// and 100, so it never asks about 98 and comes back with a shortfall.
    ///
    /// This asserts what the search does rather than what a caller might wish it did:
    /// finding the minimum on a curve like this needs a scan, at an encode, a decode, and a
    /// metric per step. What the shortfall must not do is claim the target is out of reach,
    /// which is why the rustdoc on the search says what it says.
    #[test]
    fn a_curve_that_dips_at_the_top_can_hide_the_only_quality_that_reaches_the_target() {
        let peak = 0.994_257_f32;
        let scores: Vec<f32> = (1..=100u8)
            .map(|q| match q {
                98 => peak,
                99 | 100 => 0.994_241,
                q => 0.9 + f32::from(q) * 0.000_9,
            })
            .collect();

        let (outcome, probed) = run(peak, 100, &scores);

        assert_eq!(
            probed,
            vec![50, 75, 88, 94, 97, 99, 100],
            "the probe path is what decides which qualities the search can see"
        );
        match outcome {
            QualitySearch::Shortfall {
                quality,
                output,
                score,
            } => {
                assert_eq!(quality, 100, "the shortfall carries the top of the range");
                assert_eq!(output, 100, "and that quality's own encode");
                assert!(
                    (score - 0.994_241).abs() < 1e-6,
                    "the score reported is the one the returned encode reached, got {score}"
                );
            }
            QualitySearch::Met { quality, .. } => {
                panic!("98 is not on the probe path, so nothing can be met, got {quality}")
            }
        }
    }

    /// The shortfall reports the encode it returns, not the best score the search saw. A
    /// caller reads it to learn how close the bytes in their hands are.
    #[test]
    fn the_shortfall_reports_the_score_of_the_encode_it_returns() {
        let scores: Vec<f32> = (1..=100u8)
            .map(|q| match q {
                75 => 0.98,
                100 => 0.90,
                _ => 0.50,
            })
            .collect();

        let (outcome, probed) = run(0.999, 100, &scores);

        assert!(probed.contains(&75), "the search probes 75 on its way up");
        match outcome {
            QualitySearch::Shortfall {
                quality,
                output,
                score,
            } => {
                assert_eq!(quality, 100);
                assert_eq!(output, 100);
                assert!(
                    (score - 0.90).abs() < f32::EPSILON,
                    "0.90 is what quality 100 reached; 0.98 at quality 75 is not the file returned, got {score}"
                );
            }
            QualitySearch::Met { .. } => panic!("nothing reaches 0.999 on this curve"),
        }
    }

    /// A cap narrows the range the search may use, and neither the probes nor the answer
    /// leave it.
    #[test]
    fn a_quality_cap_bounds_the_search() {
        let scores = rising();
        let (outcome, probed) = run(0.60, 40, &scores);

        assert!(
            probed.iter().all(|q| *q <= 40),
            "no probe may exceed the cap: {probed:?}"
        );
        match outcome {
            QualitySearch::Shortfall { quality, .. } => {
                assert_eq!(quality, 40, "0.60 needs quality 60, over the cap");
            }
            QualitySearch::Met { quality, .. } => panic!("quality {quality} cannot reach 0.60"),
        }
    }

    /// A cap of zero is read as one rather than leaving the range empty, so a shortfall
    /// always carries an encode to return.
    #[test]
    fn a_zero_cap_still_probes_quality_one() {
        let scores = rising();
        let (outcome, probed) = run(0.99, 0, &scores);

        assert_eq!(probed, vec![1]);
        match outcome {
            QualitySearch::Shortfall { quality, .. } => assert_eq!(quality, 1),
            QualitySearch::Met { .. } => panic!("quality 1 scores 0.01 here"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_exif_orientation, blur_image, check_output_pixel_limit, check_rotated_pixel_limit,
        from_premultiplied16, optimize_jpeg_bytes_losslessly, png_bytes_satisfying_metadata_policy,
        resize_image, resolved_output_dimensions, rotated_bounding_box, sharpen_image,
        to_premultiplied16, transform_raster,
    };
    use crate::core::{
        Artifact, ArtifactMetadata, CropRegion, Fit, MediaType, MetadataKind, MetadataPolicy,
        OptimizeMode, Position, Rotation, TransformOptions, TransformRequest, TransformResult,
        TransformWarning, WatermarkInput,
    };
    use crate::{RawArtifact, Rgba8, TransformError, sniff_artifact};
    use image::codecs::jpeg::JpegDecoder;
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::PngDecoder;
    use image::codecs::png::PngEncoder;
    use image::codecs::webp::WebPDecoder;
    use image::codecs::webp::WebPEncoder;
    use image::metadata::Orientation;
    use image::{
        ColorType, DynamicImage, GenericImageView, ImageDecoder, ImageEncoder, ImageFormat, Rgba,
        RgbaImage,
    };
    use rstest::rstest;
    use std::io::Cursor;

    /// A flat-colour JPEG written by an encoder that is not this crate's.
    const FLAT_JPEG: &[u8] = include_bytes!("../../integration/fixtures/flat.jpg");
    /// A lossless WebP written by libwebp, which compresses it far better than the plain
    /// encoder the image crate offers.
    const LIBWEBP_LOSSLESS: &[u8] =
        include_bytes!("../../integration/fixtures/libwebp-lossless.webp");

    #[test]
    fn malformed_png_palette_is_rejected_before_decode() {
        let malformed = include_bytes!("testdata/png_palette_crash.png");
        let result = super::validate_png_palette(malformed);
        assert!(
            matches!(result, Err(TransformError::DecodeFailed(_))),
            "{result:?}"
        );
        assert!(super::validate_png_palette(&crate::test_support::flat_png(2, 2)).is_ok());
    }

    #[test]
    fn oversized_webp_exif_chunk_is_rejected_before_decode() {
        let artifact = sniff_artifact(RawArtifact::new(
            include_bytes!("testdata/webp_exif_oversize.webp").to_vec(),
            None,
        ))
        .expect("WebP header sniffs");
        let result = transform_raster(TransformRequest::new(artifact, TransformOptions::default()));
        assert!(
            matches!(result, Err(TransformError::DecodeFailed(_))),
            "{result:?}"
        );
    }

    /// Reads a RIFF chunk payload straight out of a WebP container.
    fn webp_chunk_payload(bytes: &[u8], fourcc: &[u8; 4]) -> Option<Vec<u8>> {
        super::parse_webp_chunks(bytes)
            .ok()?
            .into_iter()
            .find(|chunk| &chunk.fourcc == fourcc)
            .map(|chunk| bytes[chunk.start..chunk.end].to_vec())
    }

    fn webp_icc_profile(bytes: &[u8]) -> Option<Vec<u8>> {
        webp_chunk_payload(bytes, b"ICCP")
    }

    fn png_artifact(width: u32, height: u32, fill: Rgba<u8>) -> Artifact {
        let image = RgbaImage::from_pixel(width, height, fill);
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, width, height, ColorType::Rgba8.into())
            .expect("encode png");

        Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(width),
                height: Some(height),
                frame_count: 1,
                duration: None,
                has_alpha: Some(fill[3] < u8::MAX),
                orientation: None,
            },
        )
    }

    /// Builds an opaque PNG stored as PNG color type 2 (truecolor, no alpha channel).
    fn opaque_rgb_png_artifact(width: u32, height: u32) -> Artifact {
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x * 8) as u8, (y * 8) as u8, 128])
        });
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, width, height, ColorType::Rgb8.into())
            .expect("encode png");

        let artifact = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff png");
        assert_eq!(
            artifact.metadata.has_alpha,
            Some(false),
            "fixture must start without an alpha channel"
        );
        artifact
    }

    fn encoded_png_has_alpha(bytes: &[u8]) -> bool {
        let decoder = PngDecoder::new(Cursor::new(bytes)).expect("decode png");
        decoder.color_type().has_alpha()
    }

    /// A PNG carrying an ICC profile, for the paths that only a PNG reaches.
    fn png_artifact_with_icc(icc_profile: &[u8]) -> Artifact {
        let image = image::RgbImage::from_pixel(4, 2, image::Rgb([10, 20, 30]));
        let mut bytes = Vec::new();
        let mut encoder = PngEncoder::new(&mut bytes);
        encoder
            .set_icc_profile(icc_profile.to_vec())
            .expect("set png icc profile");
        encoder
            .write_image(&image, 4, 2, ColorType::Rgb8.into())
            .expect("encode png");

        Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(4),
                height: Some(2),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        )
    }

    fn jpeg_artifact_with_metadata(
        width: u32,
        height: u32,
        orientation: Option<u16>,
        icc_profile: Option<&[u8]>,
    ) -> Artifact {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([10, 20, 30]));
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 80);
        if let Some(orientation) = orientation {
            let exif = vec![
                0x49,
                0x49,
                0x2A,
                0x00,
                0x08,
                0x00,
                0x00,
                0x00,
                0x01,
                0x00,
                0x12,
                0x01,
                0x03,
                0x00,
                0x01,
                0x00,
                0x00,
                0x00,
                orientation as u8,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
            ];
            encoder
                .set_exif_metadata(exif)
                .expect("set jpeg exif metadata");
        }
        if let Some(icc_profile) = icc_profile {
            encoder
                .set_icc_profile(icc_profile.to_vec())
                .expect("set jpeg icc profile");
        }
        encoder
            .write_image(&image, width, height, ColorType::Rgb8.into())
            .expect("encode jpeg");

        Artifact::new(
            bytes,
            MediaType::Jpeg,
            ArtifactMetadata {
                width: Some(width),
                height: Some(height),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        )
    }

    fn png_artifact_with_metadata(
        width: u32,
        height: u32,
        orientation: Option<u16>,
        icc_profile: Option<&[u8]>,
    ) -> Artifact {
        let image = RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 255]));
        let mut bytes = Vec::new();
        let mut encoder = PngEncoder::new(&mut bytes);
        if let Some(orientation) = orientation {
            let exif = vec![
                0x49,
                0x49,
                0x2A,
                0x00,
                0x08,
                0x00,
                0x00,
                0x00,
                0x01,
                0x00,
                0x12,
                0x01,
                0x03,
                0x00,
                0x01,
                0x00,
                0x00,
                0x00,
                orientation as u8,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
            ];
            encoder
                .set_exif_metadata(exif)
                .expect("set png exif metadata");
        }
        if let Some(icc_profile) = icc_profile {
            encoder
                .set_icc_profile(icc_profile.to_vec())
                .expect("set png icc profile");
        }
        encoder
            .write_image(&image, width, height, ColorType::Rgba8.into())
            .expect("encode png");

        Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(width),
                height: Some(height),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        )
    }

    /// A minimal uncompressed RGB TIFF carrying an Orientation tag.
    ///
    /// Written by hand because no encoder in the tree can set tag 274, and a binary fixture
    /// would hide what makes the file interesting.
    fn tiff_bytes_with_orientation(width: u32, height: u32, orientation: u16) -> Vec<u8> {
        const IFD_OFFSET: u32 = 8;
        const ENTRY_COUNT: u16 = 10;
        // Header, entry count, the entries themselves, and the next-IFD pointer.
        const BITS_OFFSET: u32 = IFD_OFFSET + 2 + ENTRY_COUNT as u32 * 12 + 4;
        const PIXELS_OFFSET: u32 = BITS_OFFSET + 6;

        const SHORT: u16 = 3;
        const LONG: u16 = 4;

        let byte_count = width * height * 3;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"II");
        bytes.extend_from_slice(&42u16.to_le_bytes());
        bytes.extend_from_slice(&IFD_OFFSET.to_le_bytes());
        bytes.extend_from_slice(&ENTRY_COUNT.to_le_bytes());

        let mut entry = |tag: u16, field_type: u16, count: u32, value: u32| {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&field_type.to_le_bytes());
            bytes.extend_from_slice(&count.to_le_bytes());
            // A SHORT that fits in the value field is left-aligned in it.
            if field_type == SHORT && count == 1 {
                bytes.extend_from_slice(&u16::try_from(value).expect("short value").to_le_bytes());
                bytes.extend_from_slice(&0u16.to_le_bytes());
            } else {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        };

        entry(256, SHORT, 1, width);
        entry(257, SHORT, 1, height);
        entry(258, SHORT, 3, BITS_OFFSET);
        entry(259, SHORT, 1, 1);
        entry(262, SHORT, 1, 2);
        entry(273, LONG, 1, PIXELS_OFFSET);
        entry(274, SHORT, 1, u32::from(orientation));
        entry(277, SHORT, 1, 3);
        entry(278, SHORT, 1, height);
        entry(279, LONG, 1, byte_count);

        bytes.extend_from_slice(&0u32.to_le_bytes());
        for _ in 0..3 {
            bytes.extend_from_slice(&8u16.to_le_bytes());
        }
        bytes.extend(std::iter::repeat_n(0x40u8, byte_count as usize));
        bytes
    }

    fn webp_artifact_with_metadata(
        width: u32,
        height: u32,
        orientation: Option<u16>,
        icc_profile: Option<&[u8]>,
    ) -> Artifact {
        let image = RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 255]));
        let mut bytes = Vec::new();
        let mut encoder = WebPEncoder::new_lossless(&mut bytes);
        if let Some(orientation) = orientation {
            let exif = vec![
                0x49,
                0x49,
                0x2A,
                0x00,
                0x08,
                0x00,
                0x00,
                0x00,
                0x01,
                0x00,
                0x12,
                0x01,
                0x03,
                0x00,
                0x01,
                0x00,
                0x00,
                0x00,
                orientation as u8,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
            ];
            encoder
                .set_exif_metadata(exif)
                .expect("set webp exif metadata");
        }
        if let Some(icc_profile) = icc_profile {
            encoder
                .set_icc_profile(icc_profile.to_vec())
                .expect("set webp icc profile");
        }
        encoder
            .write_image(&image, width, height, ColorType::Rgba8.into())
            .expect("encode webp");

        Artifact::new(
            bytes,
            MediaType::Webp,
            ArtifactMetadata {
                width: Some(width),
                height: Some(height),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        )
    }

    /// Creates a JPEG artifact with XMP and IPTC segments manually injected.
    fn jpeg_with_xmp_iptc() -> Artifact {
        let image = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
        let mut base_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut base_bytes, 80)
            .write_image(&image, 2, 2, ColorType::Rgb8.into())
            .expect("encode jpeg");

        let xmp_ns = b"http://ns.adobe.com/xap/1.0/\0";
        let xmp_payload = b"<x:xmpmeta>test</x:xmpmeta>";
        let xmp_data_len = xmp_ns.len() + xmp_payload.len();
        let xmp_segment_len = (xmp_data_len + 2) as u16;
        let mut xmp_segment = vec![0xFF, 0xE1];
        xmp_segment.extend_from_slice(&xmp_segment_len.to_be_bytes());
        xmp_segment.extend_from_slice(xmp_ns);
        xmp_segment.extend_from_slice(xmp_payload);

        let iptc_ns = b"Photoshop 3.0\0";
        let iptc_payload = b"\x1c\x02\x00\x00\x02OK";
        let iptc_data_len = iptc_ns.len() + iptc_payload.len();
        let iptc_segment_len = (iptc_data_len + 2) as u16;
        let mut iptc_segment = vec![0xFF, 0xED];
        iptc_segment.extend_from_slice(&iptc_segment_len.to_be_bytes());
        iptc_segment.extend_from_slice(iptc_ns);
        iptc_segment.extend_from_slice(iptc_payload);

        let mut jpeg_with_metadata = Vec::new();
        jpeg_with_metadata.extend_from_slice(&base_bytes[..2]); // SOI
        jpeg_with_metadata.extend_from_slice(&xmp_segment);
        jpeg_with_metadata.extend_from_slice(&iptc_segment);
        jpeg_with_metadata.extend_from_slice(&base_bytes[2..]); // rest of JPEG
        Artifact::new(
            jpeg_with_metadata,
            MediaType::Jpeg,
            ArtifactMetadata {
                width: Some(2),
                height: Some(2),
                ..ArtifactMetadata::default()
            },
        )
    }

    fn top_left_pixel(bytes: &[u8], format: ImageFormat) -> [u8; 4] {
        image::load_from_memory_with_format(bytes, format)
            .expect("decode image")
            .to_rgba8()
            .get_pixel(0, 0)
            .0
    }

    #[test]
    fn transform_raster_can_convert_png_to_jpeg() {
        let artifact = png_artifact(4, 3, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                ..TransformOptions::default()
            },
        ))
        .expect("convert png to jpeg");

        assert_eq!(result.artifact.media_type, MediaType::Jpeg);
        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(3));
        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
    }

    #[test]
    fn transform_raster_resizes_with_single_dimension() {
        let artifact = png_artifact(4, 2, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                width: Some(8),
                ..TransformOptions::default()
            },
        ))
        .expect("resize with width");

        assert_eq!(result.artifact.metadata.width, Some(8));
        assert_eq!(result.artifact.metadata.height, Some(4));
    }

    #[test]
    fn transform_raster_can_pad_with_background_for_contain() {
        let artifact = png_artifact(4, 2, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                width: Some(8),
                height: Some(8),
                fit: Some(Fit::Contain),
                position: Some(Position::TopLeft),
                background: Some(Rgba8 {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                ..TransformOptions::default()
            },
        ))
        .expect("contain with background");

        assert_eq!(result.artifact.metadata.width, Some(8));
        assert_eq!(result.artifact.metadata.height, Some(8));
        assert_eq!(
            top_left_pixel(&result.artifact.bytes, ImageFormat::Png),
            [10, 20, 30, 255]
        );
    }

    #[test]
    fn transform_raster_refuses_a_gif_whose_screen_has_no_pixels() {
        // Found by the nightly transform fuzzer: a GIF whose logical screen is 0x0 holds a
        // 4x3 frame. The decoder returns an empty canvas, and covering a 32x24 box with it
        // produced a 1x1 PNG, while a plain conversion failed in the encoder.
        let gif = vec![
            0x47, 0x49, 0x46, 0x38, 0x37, 0x61, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x00, 0x00, 0xff,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x03, 0x00,
            0x00, 0x02, 0x03, 0x84, 0x8f, 0x56, 0x00, 0x3b,
        ];
        for options in [
            TransformOptions {
                format: Some(MediaType::Png),
                width: Some(32),
                height: Some(24),
                fit: Some(Fit::Cover),
                ..TransformOptions::default()
            },
            TransformOptions {
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ] {
            let artifact = sniff_artifact(RawArtifact::new(gif.clone(), None)).expect("sniff gif");
            let result = transform_raster(TransformRequest::new(artifact, options));
            assert!(
                matches!(result, Err(TransformError::DecodeFailed(_))),
                "{:?}",
                result.map(|result| result.artifact.metadata)
            );
        }
    }

    #[test]
    fn transform_raster_can_cover_the_target_box() {
        let artifact = png_artifact(4, 2, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                width: Some(2),
                height: Some(2),
                fit: Some(Fit::Cover),
                ..TransformOptions::default()
            },
        ))
        .expect("cover resize");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(2));
    }

    #[test]
    fn transform_raster_can_rotate_output() {
        let artifact = png_artifact(4, 2, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                rotate: Rotation::DEG_90,
                ..TransformOptions::default()
            },
        ))
        .expect("rotate image");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(4));
    }

    #[test]
    fn transform_raster_preserves_exif_and_normalizes_orientation() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(6), None);
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                strip_metadata: false,
                preserve_exif: true,
                ..TransformOptions::default()
            },
        ))
        .expect("preserve exif");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");
        let exif = decoder
            .exif_metadata()
            .expect("read jpeg exif")
            .expect("retained exif");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(4));
        assert_eq!(
            Orientation::from_exif_chunk(&exif),
            Some(Orientation::NoTransforms)
        );
    }

    #[test]
    fn transform_raster_preserve_exif_drops_icc_profile() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(6), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                strip_metadata: false,
                preserve_exif: true,
                ..TransformOptions::default()
            },
        ))
        .expect("preserve exif only");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");

        assert_eq!(decoder.icc_profile().expect("read jpeg icc profile"), None);
    }

    #[test]
    fn transform_raster_preserve_exif_keeps_png_orientation_when_pixels_are_not_auto_oriented() {
        let artifact = png_artifact_with_metadata(4, 2, Some(6), None);
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                auto_orient: false,
                strip_metadata: false,
                preserve_exif: true,
                ..TransformOptions::default()
            },
        ))
        .expect("preserve png exif");

        let mut decoder = PngDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode png");
        let exif = decoder
            .exif_metadata()
            .expect("read png exif")
            .expect("retained png exif");

        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(2));
        assert_eq!(
            Orientation::from_exif_chunk(&exif),
            Some(Orientation::Rotate90)
        );
    }

    /// With auto-orientation on, the tag has been spent on the pixels, so keeping it would
    /// turn them a second time in the viewer.
    #[test]
    fn transform_raster_clears_a_retained_png_orientation_once_it_has_been_applied() {
        let artifact = png_artifact_with_metadata(4, 2, Some(6), None);
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                strip_metadata: false,
                preserve_exif: true,
                ..TransformOptions::default()
            },
        ))
        .expect("preserve png exif");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(4));

        let mut decoder = PngDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode png");
        let orientation = decoder
            .exif_metadata()
            .expect("read png exif")
            .and_then(|exif| Orientation::from_exif_chunk(&exif));
        assert!(
            matches!(orientation, None | Some(Orientation::NoTransforms)),
            "expected the tag to be cleared, got {orientation:?}"
        );
    }

    #[test]
    fn transform_raster_keeps_supported_metadata_when_requested() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(6), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("keep metadata");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");
        let exif = decoder
            .exif_metadata()
            .expect("read jpeg exif")
            .expect("retained exif");
        let icc_profile = decoder
            .icc_profile()
            .expect("read jpeg icc")
            .expect("retained icc");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(4));
        assert_eq!(
            Orientation::from_exif_chunk(&exif),
            Some(Orientation::NoTransforms)
        );
        assert_eq!(icc_profile, b"demo-icc-profile".to_vec());
    }

    /// A lossless optimization drops the metadata it was told to drop without decoding the
    /// scan, and keeps the colour profile, which an optimization keeps under every mode.
    #[test]
    fn transform_raster_lossless_jpeg_optimization_strips_metadata_without_reencoding() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile"));
        let input_len = artifact.bytes.len();
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossless,
                ..TransformOptions::default()
            },
        ))
        .expect("lossless jpeg optimize");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");

        assert!(result.artifact.bytes.len() < input_len);
        assert_eq!(decoder.exif_metadata().expect("read jpeg exif"), None);
        assert_eq!(
            decoder
                .icc_profile()
                .expect("read jpeg icc")
                .expect("retained icc"),
            b"demo-icc-profile".to_vec()
        );
    }

    #[test]
    fn transform_raster_lossy_jpeg_optimization_preserves_icc_by_default() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossy,
                ..TransformOptions::default()
            },
        ))
        .expect("lossy jpeg optimize should preserve icc");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");

        assert_eq!(decoder.exif_metadata().expect("read jpeg exif"), None);
        assert_eq!(
            decoder
                .icc_profile()
                .expect("read jpeg icc")
                .expect("retained icc"),
            b"demo-icc-profile".to_vec()
        );
    }

    /// `auto` reaches the same lossy encoder, so it keeps the profile for the same reason.
    ///
    /// It is the default mode of `truss optimize`, so this is the command as documented in
    /// the README rather than a mode a caller has to choose.
    #[rstest]
    #[case::auto(OptimizeMode::Auto)]
    #[case::lossy(OptimizeMode::Lossy)]
    fn an_optimized_jpeg_keeps_its_profile_whichever_mode_asked(#[case] optimize: OptimizeMode) {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize,
                ..TransformOptions::default()
            },
        ))
        .expect("the optimization should succeed");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");

        assert_eq!(
            decoder
                .icc_profile()
                .expect("read jpeg icc")
                .expect("retained icc"),
            b"demo-icc-profile".to_vec(),
            "{optimize:?} dropped the profile"
        );
    }

    /// A lossless optimization keeps it too: the pixels survive the re-encode and the
    /// profile is what says how to read them.
    #[test]
    fn a_losslessly_optimized_png_keeps_its_profile() {
        let artifact = png_artifact_with_icc(b"demo-icc-profile");
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                optimize: OptimizeMode::Lossless,
                ..TransformOptions::default()
            },
        ))
        .expect("the optimization should succeed");

        let mut decoder = PngDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode png");

        assert_eq!(
            decoder
                .icc_profile()
                .expect("read png icc")
                .expect("retained icc"),
            b"demo-icc-profile".to_vec()
        );
    }

    /// A plain encode is not an optimization and strips what it was told to strip.
    #[test]
    fn an_unoptimized_encode_still_strips_the_profile() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::None,
                strip_metadata: true,
                ..TransformOptions::default()
            },
        ))
        .expect("the encode should succeed");

        let mut decoder =
            JpegDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode jpeg");

        assert_eq!(decoder.icc_profile().expect("read jpeg icc"), None);
    }

    /// Metadata a caller asked to keep, for an output that cannot carry it, is reported.
    ///
    /// Dropping it in silence is the one answer the pipeline does not give anywhere else. TIFF
    /// carries a profile in the directory entry the format defines and nothing else, since its
    /// EXIF is its own directory rather than a block that travels; BMP carries neither.
    #[rstest]
    #[case::tiff(MediaType::Tiff, true, false)]
    #[case::bmp(MediaType::Bmp, true, true)]
    fn metadata_an_output_cannot_carry_is_reported_rather_than_dropped(
        #[case] format: MediaType,
        #[case] exif_is_dropped: bool,
        #[case] icc_is_dropped: bool,
    ) {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(format),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("the encode should succeed");

        let warnings: Vec<String> = result.warnings.iter().map(ToString::to_string).collect();

        assert_eq!(
            warnings.iter().any(|w| w.contains("EXIF")),
            exif_is_dropped,
            "{format:?} and its EXIF: {warnings:?}"
        );
        assert_eq!(
            warnings.iter().any(|w| w.contains("ICC")),
            icc_is_dropped,
            "{format:?} and its profile: {warnings:?}"
        );
    }

    /// The same silence under the other flag that names metadata to keep.
    #[test]
    fn a_preserved_exif_an_output_cannot_carry_is_reported() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), None);
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Tiff),
                preserve_exif: true,
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("the encode should succeed");

        let warnings: Vec<String> = result.warnings.iter().map(ToString::to_string).collect();

        assert!(
            warnings.iter().any(|w| w.contains("EXIF")),
            "the EXIF went missing without a word: {warnings:?}"
        );
    }

    /// A format that carries both says nothing, which is what keeps the warning meaningful.
    #[rstest]
    #[case::jpeg(MediaType::Jpeg)]
    #[case::png(MediaType::Png)]
    fn an_output_that_carries_the_metadata_warns_about_nothing(#[case] format: MediaType) {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(format),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("the encode should succeed");

        assert!(
            result.warnings.is_empty(),
            "{format:?} carries both and should warn about neither: {:?}",
            result.warnings
        );
    }

    #[test]
    fn lossless_jpeg_optimization_rejects_truncated_scan_data() {
        let mut bytes = jpeg_artifact_with_metadata(4, 2, Some(1), Some(b"demo-icc-profile")).bytes;
        bytes.truncate(bytes.len() - 2);

        let error = optimize_jpeg_bytes_losslessly(&bytes, MetadataPolicy::StripAll)
            .expect_err("truncated jpeg should be rejected");

        assert_eq!(
            error,
            TransformError::InvalidInput("input is not a valid JPEG bitstream".to_string())
        );
    }

    #[cfg(feature = "webp-lossy")]
    #[test]
    // Regression test for https://github.com/nao1215/truss/issues/279: `--mode lossy
    // --format webp` used to fail outright on any ICC-bearing input, and because a strip
    // request is upgraded to "preserve ICC" for lossy output, no flag combination worked.
    fn transform_raster_lossy_webp_optimization_embeds_icc_profile() {
        let artifact = jpeg_artifact_with_metadata(4, 2, None, Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                optimize: OptimizeMode::Lossy,
                ..TransformOptions::default()
            },
        ))
        .expect("lossy webp optimize should embed the ICC profile");

        assert_eq!(result.artifact.media_type, MediaType::Webp);
        assert_eq!(
            webp_icc_profile(&result.artifact.bytes).as_deref(),
            Some(b"demo-icc-profile".as_slice())
        );
        assert!(
            !result
                .warnings
                .contains(&TransformWarning::MetadataDropped(MetadataKind::Icc))
        );
    }

    #[test]
    fn transform_raster_lossy_webp_succeeds_for_icc_input_with_strip_metadata() {
        let artifact = jpeg_artifact_with_metadata(4, 2, None, Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                optimize: OptimizeMode::Lossy,
                strip_metadata: true,
                ..TransformOptions::default()
            },
        ))
        .expect("--strip-metadata must never be the reason a command fails");

        // The strip request is upgraded to PreserveIcc for lossy output so colors stay
        // correct; that upgrade is only meaningful now that the profile can be written.
        assert_eq!(
            webp_icc_profile(&result.artifact.bytes).as_deref(),
            Some(b"demo-icc-profile".as_slice())
        );
    }

    #[test]
    fn transform_raster_lossy_webp_keeps_exif_and_icc_with_keep_metadata() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(6), Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                optimize: OptimizeMode::Lossy,
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("keep-metadata lossy webp should succeed");

        assert_eq!(
            webp_icc_profile(&result.artifact.bytes).as_deref(),
            Some(b"demo-icc-profile".as_slice())
        );
        assert!(
            webp_chunk_payload(&result.artifact.bytes, b"EXIF").is_some(),
            "EXIF should ride in an EXIF chunk"
        );
        assert!(
            result.warnings.is_empty(),
            "nothing was dropped, got: {:?}",
            result.warnings
        );
    }

    #[test]
    fn transform_raster_lossy_webp_output_is_decodable_after_injection() {
        let artifact = jpeg_artifact_with_metadata(8, 8, None, Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                optimize: OptimizeMode::Lossy,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        // The rewritten container must still be a valid WebP for decoders and for sniffing.
        let sniffed =
            sniff_artifact(RawArtifact::new(result.artifact.bytes.clone(), None)).expect("sniff");
        assert_eq!(sniffed.media_type, MediaType::Webp);
        assert_eq!(sniffed.metadata.width, Some(8));
        assert_eq!(sniffed.metadata.height, Some(8));

        let decoded =
            image::load_from_memory_with_format(&result.artifact.bytes, image::ImageFormat::WebP)
                .expect("decode injected webp");
        assert_eq!(decoded.dimensions(), (8, 8));

        let mut decoder =
            WebPDecoder::new(Cursor::new(&result.artifact.bytes)).expect("webp decoder");
        assert_eq!(
            decoder.icc_profile().expect("icc").as_deref(),
            Some(b"demo-icc-profile".as_slice())
        );
    }

    #[test]
    fn transform_raster_lossless_webp_gains_an_xmp_chunk() {
        let artifact = jpeg_with_xmp_iptc();
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("lossless webp keep-metadata should succeed");

        assert!(
            webp_chunk_payload(&result.artifact.bytes, b"XMP ").is_some(),
            "XMP should be injected as an `XMP ` chunk"
        );
        // IPTC has no WebP container chunk, so only that warning survives.
        assert_eq!(
            result.warnings,
            vec![TransformWarning::MetadataDropped(MetadataKind::Iptc)]
        );
    }

    /// The rewrite drops exactly the chunks the policy names and leaves the container
    /// readable, so the input's own pixels stay a legal answer for a policy that strips.
    #[rstest]
    #[case(MetadataPolicy::StripAll, &[])]
    #[case(MetadataPolicy::PreserveIcc, &[b"ICCP"])]
    #[case(MetadataPolicy::PreserveExif, &[b"EXIF"])]
    fn webp_bytes_satisfying_metadata_policy_drops_only_what_the_policy_names(
        #[case] policy: MetadataPolicy,
        #[case] kept: &[&[u8; 4]],
    ) {
        use super::{inject_webp_metadata, webp_bytes_satisfying_metadata_policy};

        let plain = transform_raster(TransformRequest::new(
            png_artifact(9, 5, Rgba([10, 20, 30, 255])),
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("encode lossy webp")
        .artifact
        .bytes;
        let carrying = inject_webp_metadata(&plain, Some(b"icc"), Some(b"exif"), Some(b"xmp"))
            .expect("inject");

        let rewritten = webp_bytes_satisfying_metadata_policy(&carrying, policy)
            .expect("a WebP container truss wrote is one it can rewrite");

        for fourcc in [b"ICCP", b"EXIF", b"XMP "] {
            assert_eq!(
                webp_chunk_payload(&rewritten, fourcc).is_some(),
                kept.contains(&fourcc),
                "{}",
                String::from_utf8_lossy(fourcc)
            );
        }
        let vp8x = webp_chunk_payload(&rewritten, b"VP8X").expect("VP8X chunk");
        // ICC (0x20) | EXIF (0x08) | XMP (0x04): a flag for a chunk that is gone would
        // make the file invalid.
        assert_eq!(
            vp8x[0] & 0x2C,
            kept.iter().fold(0u8, |flags, fourcc| flags
                | match *fourcc {
                    b"ICCP" => 0x20,
                    b"EXIF" => 0x08,
                    _ => 0x04,
                }),
        );
        assert!(rewritten.len() < carrying.len());
        image::load_from_memory(&rewritten).expect("the rewritten container still decodes");
    }

    /// A policy that keeps everything has nothing to drop, so the file is its own answer.
    #[test]
    fn webp_bytes_satisfying_metadata_policy_returns_a_kept_file_byte_for_byte() {
        use super::{inject_webp_metadata, webp_bytes_satisfying_metadata_policy};

        let plain = transform_raster(TransformRequest::new(
            png_artifact(9, 5, Rgba([10, 20, 30, 255])),
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("encode lossy webp")
        .artifact
        .bytes;
        let carrying = inject_webp_metadata(&plain, Some(b"icc"), Some(b"exif"), Some(b"xmp"))
            .expect("inject");

        assert_eq!(
            webp_bytes_satisfying_metadata_policy(&carrying, MetadataPolicy::KeepAll).as_deref(),
            Some(&carrying[..])
        );
        // And so does a file that carries none of the three, whatever the policy is.
        assert_eq!(
            webp_bytes_satisfying_metadata_policy(&plain, MetadataPolicy::StripAll).as_deref(),
            Some(&plain[..])
        );
    }

    #[test]
    fn inject_webp_metadata_promotes_a_simple_container_to_the_extended_format() {
        use super::inject_webp_metadata;

        let plain = transform_raster(TransformRequest::new(
            png_artifact(9, 5, Rgba([10, 20, 30, 255])),
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("encode lossy webp")
        .artifact
        .bytes;
        assert!(
            webp_chunk_payload(&plain, b"VP8X").is_none(),
            "libwebp should emit a simple container for this input"
        );

        let injected = inject_webp_metadata(&plain, Some(b"icc"), Some(b"exif"), Some(b"xmp"))
            .expect("inject");

        let vp8x = webp_chunk_payload(&injected, b"VP8X").expect("VP8X chunk");
        assert_eq!(vp8x.len(), 10);
        // ICC (0x20) | EXIF (0x08) | XMP (0x04)
        assert_eq!(vp8x[0] & 0x2C, 0x2C);
        assert_eq!(&vp8x[4..7], &[8, 0, 0], "canvas width minus one");
        assert_eq!(&vp8x[7..10], &[4, 0, 0], "canvas height minus one");

        assert_eq!(
            webp_chunk_payload(&injected, b"ICCP").as_deref(),
            Some(&b"icc"[..])
        );
        assert_eq!(
            webp_chunk_payload(&injected, b"EXIF").as_deref(),
            Some(&b"exif"[..])
        );
        assert_eq!(
            webp_chunk_payload(&injected, b"XMP ").as_deref(),
            Some(&b"xmp"[..])
        );

        let sniffed = sniff_artifact(RawArtifact::new(injected, None)).expect("sniff");
        assert_eq!(sniffed.metadata.width, Some(9));
        assert_eq!(sniffed.metadata.height, Some(5));
    }

    #[test]
    fn inject_webp_metadata_reuses_an_existing_vp8x_and_keeps_the_alpha_flag() {
        use super::inject_webp_metadata;

        // A transparent image makes libwebp emit an extended container (VP8X + ALPH),
        // so the injector must extend the existing header rather than build a new one.
        let transparent = transform_raster(TransformRequest::new(
            png_artifact(8, 8, Rgba([10, 20, 30, 128])),
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("encode lossy webp")
        .artifact
        .bytes;
        let before = webp_chunk_payload(&transparent, b"VP8X").expect("VP8X chunk");
        assert_eq!(before[0] & 0x10, 0x10, "libwebp should flag alpha");

        let injected =
            inject_webp_metadata(&transparent, Some(b"icc"), None, None).expect("inject");

        let after = webp_chunk_payload(&injected, b"VP8X").expect("VP8X chunk");
        assert_eq!(after[0] & 0x10, 0x10, "the alpha flag must survive");
        assert_eq!(after[0] & 0x20, 0x20, "the ICC flag must be set");
        assert_eq!(
            after[4..10],
            before[4..10],
            "the canvas size must not change"
        );
        assert_eq!(
            webp_chunk_payload(&injected, b"ICCP").as_deref(),
            Some(&b"icc"[..])
        );

        let sniffed = sniff_artifact(RawArtifact::new(injected, None)).expect("sniff");
        assert_eq!(sniffed.metadata.has_alpha, Some(true));
        assert_eq!(sniffed.metadata.width, Some(8));
    }

    #[test]
    fn inject_webp_metadata_is_a_no_op_without_payloads() {
        use super::inject_webp_metadata;

        let plain = transform_raster(TransformRequest::new(
            png_artifact(4, 4, Rgba([10, 20, 30, 255])),
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("encode lossy webp")
        .artifact
        .bytes;

        assert_eq!(
            inject_webp_metadata(&plain, None, None, None).expect("inject"),
            plain
        );
    }

    #[test]
    fn inject_webp_metadata_rejects_non_webp_bytes() {
        use super::inject_webp_metadata;

        let error = inject_webp_metadata(b"not a webp file", Some(b"icc"), None, None)
            .expect_err("must not rewrite foreign bytes");
        assert!(matches!(error, TransformError::EncodeFailed(_)));
    }

    #[test]
    fn transform_raster_keeps_metadata_in_png_output() {
        let artifact = jpeg_artifact_with_metadata(4, 2, None, Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("keep metadata in png output");

        let mut decoder = PngDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode png");
        let icc_profile = decoder
            .icc_profile()
            .expect("read png icc")
            .expect("retained png icc");

        assert_eq!(icc_profile, b"demo-icc-profile".to_vec());
    }

    #[test]
    fn transform_raster_keeps_metadata_from_webp_input() {
        let artifact = webp_artifact_with_metadata(4, 2, None, Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("keep metadata from webp input");

        let mut decoder =
            WebPDecoder::new(Cursor::new(&result.artifact.bytes)).expect("decode webp");
        let icc_profile = decoder
            .icc_profile()
            .expect("read webp icc")
            .expect("retained webp icc");

        assert_eq!(icc_profile, b"demo-icc-profile".to_vec());
    }

    #[test]
    fn transform_raster_keep_metadata_succeeds_when_input_has_no_metadata() {
        let artifact = png_artifact(4, 3, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("keep metadata should succeed when nothing is present");

        assert_eq!(result.artifact.media_type, MediaType::Png);
        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(3));
    }

    /// A TIFF input's ICC profile is read, so it can travel to a format that carries one.
    #[test]
    fn transform_raster_carries_a_tiff_inputs_icc_profile_to_a_jpeg() {
        let source = png_artifact_with_icc(b"demo-icc-profile");
        let tiff = transform_raster(TransformRequest::new(
            source,
            TransformOptions {
                format: Some(MediaType::Tiff),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("encode a tiff carrying a profile")
        .artifact;

        let jpeg = transform_raster(TransformRequest::new(
            Artifact::new(tiff.bytes, MediaType::Tiff, tiff.metadata),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("tiff to jpeg with keep-metadata")
        .artifact;

        let mut decoder = JpegDecoder::new(Cursor::new(&jpeg.bytes)).expect("open the jpeg");
        assert_eq!(
            decoder.icc_profile().expect("read icc").as_deref(),
            Some(b"demo-icc-profile".as_slice()),
            "the profile the tiff carried reached the jpeg"
        );
    }

    /// TIFF output carries the profile in the directory entry the format defines for it.
    #[test]
    fn transform_raster_writes_an_icc_profile_into_a_tiff() {
        let artifact = png_artifact_with_icc(b"demo-icc-profile");
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Tiff),
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("keep-metadata tiff should succeed");

        let mut decoder =
            super::TiffDecoder::new(Cursor::new(&result.artifact.bytes)).expect("open the tiff");
        assert_eq!(
            decoder.icc_profile().expect("read icc").as_deref(),
            Some(b"demo-icc-profile".as_slice())
        );
        assert!(
            !result.warnings.iter().any(|warning| matches!(
                warning,
                TransformWarning::MetadataDropped(MetadataKind::Icc)
            )),
            "the profile was not dropped, got: {:?}",
            result.warnings
        );
    }

    /// Stripping still strips: the entry is written only when the policy kept the profile.
    #[test]
    fn transform_raster_writes_no_icc_profile_into_a_stripped_tiff() {
        let artifact = png_artifact_with_icc(b"demo-icc-profile");
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Tiff),
                ..TransformOptions::default()
            },
        ))
        .expect("strip-metadata tiff should succeed");

        let mut decoder =
            super::TiffDecoder::new(Cursor::new(&result.artifact.bytes)).expect("open the tiff");
        assert_eq!(decoder.icc_profile().expect("read icc"), None);
    }

    /// A GIF input's ICC profile is read from the application extension that carries it.
    ///
    /// No encoder in this repository writes one, so the fixture is built here: the extension is
    /// `ICCRGBG1012` followed by the profile in sub-blocks, which is what the GIF89a colour
    /// management convention defines and what the `image` crate's decoder reads.
    #[test]
    fn transform_raster_reads_a_gif_inputs_icc_profile() {
        const PROFILE: &[u8] = b"demo-icc-profile";
        let mut gif = include_bytes!("../../integration/fixtures/sample.gif").to_vec();

        // Past the six-byte signature and the seven-byte logical screen descriptor, then past
        // the global colour table when the descriptor says there is one.
        let packed = gif[10];
        let mut at = 13;
        if packed & 0x80 != 0 {
            at += 3 * (1 << ((packed & 0x07) + 1));
        }

        let mut extension = vec![0x21, 0xFF, 0x0B];
        extension.extend_from_slice(b"ICCRGBG1012");
        for chunk in PROFILE.chunks(255) {
            extension.push(u8::try_from(chunk.len()).expect("a chunk of at most 255 bytes"));
            extension.extend_from_slice(chunk);
        }
        extension.push(0);
        gif.splice(at..at, extension);

        let artifact = sniff_artifact(RawArtifact::new(gif, None)).expect("sniff the gif");
        let metadata = super::read_input_metadata(&artifact).expect("read the gif's metadata");
        assert_eq!(metadata.icc_profile.as_deref(), Some(PROFILE));
    }

    /// A gradient, so every stage has something to change: a flat fill survives a blur.
    fn gradient_artifact(width: u32, height: u32) -> Artifact {
        let mut image = RgbaImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            *pixel = Rgba([
                (x * 9 % 256) as u8,
                (y * 9 % 256) as u8,
                ((x * y) % 256) as u8,
                255,
            ]);
        }
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, width, height, ColorType::Rgba8.into())
            .expect("encode png");

        Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(width),
                height: Some(height),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        )
    }

    /// Every pipeline stage changes the picture, for every output format.
    ///
    /// The stages and the formats are chosen independently by a caller, so the pipeline is a
    /// grid rather than a list and a hole in it is a stage that does nothing for one format
    /// while working for the rest. That is not hypothetical: a TIFF's profile was dropped while
    /// every other format's travelled. That cell is on the metadata axis, which the retention
    /// tests cover; this covers the geometry and the effects, where a silent no-op would show
    /// as output that matches the untouched one byte for byte.
    #[rstest]
    #[case::jpeg(MediaType::Jpeg)]
    #[case::png(MediaType::Png)]
    #[case::webp(MediaType::Webp)]
    #[case::bmp(MediaType::Bmp)]
    #[case::tiff(MediaType::Tiff)]
    fn every_stage_changes_the_picture_for_every_output_format(#[case] format: MediaType) {
        let source = gradient_artifact(24, 24);
        let watermark = gradient_artifact(6, 6);

        let encode = |options: TransformOptions, watermark: Option<WatermarkInput>| {
            let request = match watermark {
                Some(watermark) => {
                    TransformRequest::with_watermark(source.clone(), options, watermark)
                }
                None => TransformRequest::new(source.clone(), options),
            };
            transform_raster(request)
                .unwrap_or_else(|error| panic!("{format:?} refused a stage: {error}"))
                .artifact
                .bytes
        };

        let base = encode(
            TransformOptions {
                format: Some(format),
                ..TransformOptions::default()
            },
            None,
        );

        let stages: [(&str, TransformOptions, Option<WatermarkInput>); 7] = [
            (
                "rotate",
                TransformOptions {
                    rotate: Rotation::DEG_90,
                    ..TransformOptions::default()
                },
                None,
            ),
            (
                "crop",
                TransformOptions {
                    crop: Some(CropRegion {
                        x: 2,
                        y: 2,
                        width: 12,
                        height: 12,
                    }),
                    ..TransformOptions::default()
                },
                None,
            ),
            (
                "resize",
                TransformOptions {
                    width: Some(12),
                    height: Some(12),
                    ..TransformOptions::default()
                },
                None,
            ),
            (
                "blur",
                TransformOptions {
                    blur: Some(3.0),
                    ..TransformOptions::default()
                },
                None,
            ),
            (
                "sharpen",
                TransformOptions {
                    sharpen: Some(3.0),
                    ..TransformOptions::default()
                },
                None,
            ),
            (
                "grayscale",
                TransformOptions {
                    grayscale: true,
                    ..TransformOptions::default()
                },
                None,
            ),
            (
                "watermark",
                TransformOptions {
                    ..TransformOptions::default()
                },
                Some(WatermarkInput::new(watermark.clone())),
            ),
        ];

        for (name, options, watermark) in stages {
            let with_stage = encode(
                TransformOptions {
                    format: Some(format),
                    ..options
                },
                watermark,
            );
            assert_ne!(
                with_stage, base,
                "{name} left a {format:?} output identical to the untouched one, so the stage did nothing"
            );
        }
    }

    /// The README's metadata table says what `retain_supported` does.
    ///
    /// The two have drifted once already: a format gained EXIF and a profile and the table went
    /// on saying it carried neither, in the document a reader looks at first. The rule is one
    /// `match` and the table is one row per format, so the check is a comparison rather than a
    /// parse, and a format that gains or loses a kind fails here until the row follows.
    #[test]
    fn the_readme_metadata_table_says_what_each_format_retains() {
        const README: &str = include_str!("../../README.md");

        let expected: Vec<String> = [
            MediaType::Jpeg,
            MediaType::Png,
            MediaType::Webp,
            MediaType::Bmp,
            MediaType::Tiff,
        ]
        .into_iter()
        .map(|format| {
            // Everything present, so what survives is what the format can carry rather than
            // what this input happened to have.
            let all = super::RetainedMetadata {
                exif_metadata: Some(vec![0]),
                icc_profile: Some(vec![0]),
                xmp_metadata: Some(vec![0]),
                iptc_metadata: Some(vec![0]),
            };
            let (kept, _) = all.retain_supported(format);
            let yes_no = |carried: bool| if carried { "yes" } else { "no" };
            format!(
                "| {} | {} | {} | {} | {} |",
                match format {
                    MediaType::Jpeg => "JPEG",
                    MediaType::Png => "PNG",
                    MediaType::Webp => "WebP",
                    MediaType::Bmp => "BMP",
                    MediaType::Tiff => "TIFF",
                    other => panic!("{other:?} has no row in the table"),
                },
                yes_no(kept.icc_profile.is_some()),
                yes_no(kept.exif_metadata.is_some()),
                yes_no(kept.xmp_metadata.is_some()),
                yes_no(kept.iptc_metadata.is_some()),
            )
        })
        .collect();

        let readme = README.replace("\r\n", "\n");
        for row in &expected {
            assert!(
                readme.contains(row.as_str()),
                "README.md has no row `{row}`; the table and `retain_supported` have drifted"
            );
        }
    }

    #[cfg(feature = "webp-lossy")]
    #[test]
    fn transform_raster_encodes_lossy_webp_with_quality() {
        let artifact = png_artifact(4, 3, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("lossy webp encode should succeed");

        assert_eq!(result.artifact.media_type, MediaType::Webp);
        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(3));
        // Lossy output should be smaller than lossless for non-trivial images.
        assert!(!result.artifact.bytes.is_empty());
    }

    #[cfg(feature = "webp-lossy")]
    #[test]
    fn transform_raster_lossy_webp_smaller_at_lower_quality() {
        let artifact = png_artifact(16, 16, Rgba([128, 64, 32, 255]));
        let high_q = transform_raster(TransformRequest::new(
            artifact.clone(),
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(95),
                ..TransformOptions::default()
            },
        ))
        .expect("high quality webp");

        let low_q = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                quality: Some(10),
                ..TransformOptions::default()
            },
        ))
        .expect("low quality webp");

        // Lower quality should generally produce smaller output.
        assert!(
            low_q.artifact.bytes.len() <= high_q.artifact.bytes.len(),
            "low quality ({}) should be <= high quality ({})",
            low_q.artifact.bytes.len(),
            high_q.artifact.bytes.len()
        );
    }

    #[cfg(feature = "webp-lossy")]
    #[test]
    fn transform_raster_lossy_webp_carries_metadata_that_existed() {
        let artifact = webp_artifact_with_metadata(4, 2, None, Some(b"demo-icc-profile"));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Webp),
                strip_metadata: false,
                quality: Some(80),
                ..TransformOptions::default()
            },
        ))
        .expect("lossy webp quality encode should succeed");

        assert_eq!(
            webp_icc_profile(&result.artifact.bytes).as_deref(),
            Some(b"demo-icc-profile".as_slice())
        );
        assert!(
            result.warnings.is_empty(),
            "nothing was dropped, got: {:?}",
            result.warnings
        );
    }

    /// A codec that panics is reported as its own failure rather than as a dead worker.
    #[cfg(feature = "webp-lossy")]
    #[test]
    fn a_panicking_codec_is_reported_as_its_failure() {
        // The default hook would print the panic message and its backtrace note, which is
        // noise in the test output and nothing this asserts on.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let contained = super::contain_codec_panic::<()>(
            || TransformError::EncodeFailed("the WebP encoder failed on this image".into()),
            || panic!("attempt to multiply with overflow"),
        );
        std::panic::set_hook(previous);

        assert_eq!(
            contained,
            Err(TransformError::EncodeFailed(
                "the WebP encoder failed on this image".to_string()
            ))
        );
    }

    /// Containment does not change what a codec call that works, or that fails for a reason
    /// the codec reports, comes back as.
    #[cfg(feature = "webp-lossy")]
    #[test]
    fn containment_passes_a_result_through_unchanged() {
        assert_eq!(
            super::contain_codec_panic(|| TransformError::DecodeFailed("unused".into()), || Ok(7)),
            Ok(7)
        );
        assert_eq!(
            super::contain_codec_panic::<u8>(
                || TransformError::EncodeFailed("unused".into()),
                || Err(TransformError::EncodeFailed(
                    "the WebP encoder refused this image".to_string()
                ))
            ),
            Err(TransformError::EncodeFailed(
                "the WebP encoder refused this image".to_string()
            ))
        );
    }

    #[test]
    fn apply_exif_orientation_rotates_dimensions() {
        let image =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 2, Rgba([10, 20, 30, 255])));
        let rotated = apply_exif_orientation(image, 6);

        assert_eq!(rotated.dimensions(), (2, 4));
    }

    #[test]
    fn input_pixel_limit_accepts_boundary() {
        use super::check_input_pixel_limit;
        // 10000 * 10000 = 100_000_000 == MAX_DECODED_PIXELS
        let input = Artifact::new(
            vec![],
            MediaType::Png,
            ArtifactMetadata {
                width: Some(10000),
                height: Some(10000),
                ..ArtifactMetadata::default()
            },
        );
        check_input_pixel_limit(&input).unwrap();
    }

    #[test]
    fn input_pixel_limit_rejects_oversized() {
        use super::check_input_pixel_limit;
        // 10001 * 10000 = 100_010_000 > MAX_DECODED_PIXELS
        let input = Artifact::new(
            vec![],
            MediaType::Png,
            ArtifactMetadata {
                width: Some(10001),
                height: Some(10000),
                ..ArtifactMetadata::default()
            },
        );
        let err = check_input_pixel_limit(&input).unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
    }

    #[test]
    fn output_pixel_limit_accepts_boundary() {
        use super::check_output_pixel_limit;
        // 8192 * 8192 = 67_108_864 == MAX_OUTPUT_PIXELS
        let image = image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            8192,
            8192,
            Rgba([0, 0, 0, 255]),
        ));
        check_output_pixel_limit(&image, Some(8192), Some(8192), None, false, MediaType::Png)
            .unwrap();
    }

    #[test]
    fn output_pixel_limit_rejects_oversized() {
        use super::check_output_pixel_limit;
        // 8193 * 8192 = 67_117_056 > MAX_OUTPUT_PIXELS (67_108_864)
        let image =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 255])));
        let err =
            check_output_pixel_limit(&image, Some(8193), Some(8192), None, false, MediaType::Png)
                .unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
    }

    /// The output size a format cannot hold is refused from the dimensions, not by the encoder.
    ///
    /// JPEG stops at 65535 on an axis and WebP at 16383, while `MAX_OUTPUT_PIXELS`
    /// allows both as long as the other axis is small enough, so the request is legal by
    /// every limit truss states and impossible for the encoder that would run.
    #[rstest]
    #[case::jpeg_last_legal(MediaType::Jpeg, 65535, 1, true)]
    #[case::jpeg_first_illegal(MediaType::Jpeg, 65536, 1, false)]
    #[case::jpeg_first_illegal_on_height(MediaType::Jpeg, 1, 65536, false)]
    #[case::webp_last_legal(MediaType::Webp, 16383, 1, true)]
    #[case::webp_first_illegal(MediaType::Webp, 16384, 1, false)]
    #[case::webp_first_illegal_on_height(MediaType::Webp, 1, 16384, false)]
    #[case::png_has_no_ceiling(MediaType::Png, 65536, 1, true)]
    #[case::bmp_has_no_ceiling(MediaType::Bmp, 65536, 1, true)]
    #[case::tiff_has_no_ceiling(MediaType::Tiff, 65536, 1, true)]
    fn output_dimension_ceiling_refuses_what_the_format_cannot_hold(
        #[case] format: MediaType,
        #[case] width: u32,
        #[case] height: u32,
        #[case] accepted: bool,
    ) {
        use super::check_output_pixel_limit;
        let image =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 255])));
        let result = check_output_pixel_limit(
            &image,
            Some(width),
            Some(height),
            Some(Fit::Fill),
            false,
            format,
        );

        match (accepted, result) {
            (true, Ok(())) => {}
            (false, Err(TransformError::LimitExceeded(message))) => {
                assert!(
                    message.contains(format.as_name()),
                    "the refusal should name the format: {message}"
                );
            }
            (_, other) => panic!("unexpected result for {format:?} {width}x{height}: {other:?}"),
        }
    }

    /// A WebP too wide for the lossy encoder is refused rather than unwinding through it.
    ///
    /// The `webp` crate's `encode` returns no `Result`, so it unwraps libwebp's
    /// `VP8_ENC_ERROR_BAD_DIMENSION`. Reaching it needs the lossy path, which is what
    /// `quality` selects.
    #[test]
    fn transform_refuses_a_lossy_webp_the_encoder_cannot_hold() {
        let input = png_artifact(8, 8, Rgba([10, 20, 30, 255]));
        let err = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                width: Some(16384),
                height: Some(1),
                fit: Some(Fit::Fill),
                format: Some(MediaType::Webp),
                quality: Some(50),
                ..TransformOptions::default()
            },
        ))
        .expect_err("a webp wider than the format holds");

        assert!(
            matches!(err, TransformError::LimitExceeded(_)),
            "expected LimitExceeded, got {err:?}"
        );
    }

    /// The same size under every `optimize` mode, because the mode is what picks the encoder
    /// and the two encoders disagree about 16384 by exactly one pixel.
    #[rstest]
    #[case::none(OptimizeMode::None)]
    #[case::auto(OptimizeMode::Auto)]
    #[case::lossy(OptimizeMode::Lossy)]
    #[case::lossless(OptimizeMode::Lossless)]
    fn a_webp_past_the_ceiling_is_refused_under_every_optimize_mode(
        #[case] optimize: OptimizeMode,
    ) {
        let input = png_artifact(8, 8, Rgba([10, 20, 30, 255]));
        let err = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                width: Some(16384),
                height: Some(1),
                fit: Some(Fit::Fill),
                format: Some(MediaType::Webp),
                optimize,
                ..TransformOptions::default()
            },
        ))
        .expect_err("a webp wider than the format holds");

        assert!(
            matches!(err, TransformError::LimitExceeded(_)),
            "expected LimitExceeded for {optimize:?}, got {err:?}"
        );
    }

    /// A size the lossy encoder refuses is an error rather than a panic, even reached directly.
    ///
    /// The check above makes this unreachable through the pipeline. It stays because the
    /// containment is what covers whatever else the crate unwraps on.
    #[cfg(feature = "webp-lossy")]
    #[test]
    fn encode_webp_lossy_bytes_reports_an_oversized_image_rather_than_unwinding() {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16384,
            1,
            image::Rgb([1, 2, 3]),
        ));
        let err = super::encode_webp_lossy_bytes(&image, 50)
            .expect_err("libwebp refuses an axis past 16383");

        assert!(
            matches!(err, TransformError::EncodeFailed(_)),
            "expected EncodeFailed, got {err:?}"
        );
    }

    #[test]
    fn transform_rejects_oversized_output() {
        let input = png_artifact(100, 100, Rgba([10, 20, 30, 255]));
        let err = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                width: Some(8193),
                height: Some(8192),
                ..TransformOptions::default()
            },
        ))
        .unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
        assert!(err.to_string().contains("output image"));
    }

    // Regression tests for https://github.com/nao1215/truss/issues/253: every decoded image
    // was widened to RGBA8 before encoding, so an opaque RGB PNG came back RGBA — a larger
    // file, and a same-format pass that silently changed the color model.
    #[test]
    fn transform_raster_keeps_opaque_rgb_png_without_alpha() {
        let input = opaque_rgb_png_artifact(16, 16);
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(
            !encoded_png_has_alpha(&result.artifact.bytes),
            "a no-op same-format pass must not add an alpha channel"
        );
        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
        let round_tripped =
            sniff_artifact(RawArtifact::new(result.artifact.bytes, None)).expect("sniff output");
        assert_eq!(round_tripped.metadata.has_alpha, Some(false));
    }

    #[test]
    fn transform_raster_keeps_opaque_rgb_png_without_alpha_after_resize() {
        let input = opaque_rgb_png_artifact(16, 16);
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Png),
                width: Some(8),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(!encoded_png_has_alpha(&result.artifact.bytes));
        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
    }

    #[test]
    fn transform_raster_keeps_alpha_for_a_transparent_png() {
        let input = png_artifact(4, 4, Rgba([10, 20, 30, 128]));
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(
            encoded_png_has_alpha(&result.artifact.bytes),
            "transparency must survive the round trip"
        );
        assert_eq!(result.artifact.metadata.has_alpha, Some(true));
    }

    #[test]
    fn transform_raster_narrows_a_fully_opaque_rgba_png_to_rgb() {
        // Dropping an all-opaque alpha channel is pixel-lossless and shrinks the output.
        let input = png_artifact(4, 4, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(!encoded_png_has_alpha(&result.artifact.bytes));
        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
    }

    /// A 4x4 image whose pixels are all partly transparent, each a different colour, so a
    /// channel that moves by one level anywhere shows up.
    fn translucent_image() -> RgbaImage {
        RgbaImage::from_fn(4, 4, |x, y| {
            let i = (y * 4 + x) as u8;
            Rgba([63 + i * 11, 95 + i * 7, 10 + i * 13, 30 + i * 13])
        })
    }

    fn translucent_artifact() -> Artifact {
        let image = translucent_image();
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 4, 4, ColorType::Rgba8.into())
            .expect("encode png");
        sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff png")
    }

    fn resize_translucent(
        width: u32,
        height: u32,
        fit: Fit,
        without_enlargement: bool,
    ) -> RgbaImage {
        let result = transform_raster(TransformRequest::new(
            translucent_artifact(),
            TransformOptions {
                width: Some(width),
                height: Some(height),
                fit: Some(fit),
                without_enlargement,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");
        image::load_from_memory(&result.artifact.bytes)
            .expect("decode output")
            .to_rgba8()
    }

    #[rstest]
    // The box is the image: nothing is resized or padded.
    #[case::same_size(4, 4, 0)]
    // The box is wider: the image is centred with two columns of padding on each side.
    #[case::padded(8, 4, 2)]
    fn contain_keeps_translucent_pixels_over_a_transparent_fill(
        #[case] width: u32,
        #[case] height: u32,
        #[case] offset: u32,
    ) {
        let output = resize_translucent(width, height, Fit::Contain, false);
        let content = image::imageops::crop_imm(&output, offset, 0, 4, 4).to_image();
        assert_eq!(content, translucent_image());
        // The padding is the transparent fill the content was placed onto.
        for x in (0..offset).chain(offset + 4..width) {
            for y in 0..height {
                assert_eq!(
                    output.get_pixel(x, y),
                    &Rgba([0, 0, 0, 0]),
                    "padding at {x},{y}"
                );
            }
        }
    }

    #[rstest]
    // The box is narrower than the image at its own scale, so the middle two columns are cut.
    #[case::cropped(2, 4, false)]
    // The box is taller than the image, and --without-enlargement keeps the scale at one, so
    // the output is the middle two columns at the image's own height.
    #[case::clamped(2, 8, true)]
    fn cover_keeps_translucent_pixels_when_it_crops(
        #[case] width: u32,
        #[case] height: u32,
        #[case] without_enlargement: bool,
    ) {
        let output = resize_translucent(width, height, Fit::Cover, without_enlargement);
        let expected = image::imageops::crop_imm(&translucent_image(), 1, 0, 2, 4).to_image();
        assert_eq!(output, expected);
    }

    /// Runs `options` over a 16x16 PNG whose left half is a visible color, half of it
    /// translucent, and whose right half is fully transparent and stores `hidden` as its color.
    fn transform_with_hidden_color(hidden: [u8; 3], options: TransformOptions) -> RgbaImage {
        let source = RgbaImage::from_fn(16, 16, |x, y| match (x, y) {
            (8.., _) => Rgba([hidden[0], hidden[1], hidden[2], 0]),
            (_, 8..) => Rgba([200, 60, 90, 128]),
            _ => Rgba([200, 60, 90, 255]),
        });
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&source, 16, 16, ColorType::Rgba8.into())
            .expect("encode png");
        let input = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff png");
        let result = transform_raster(TransformRequest::new(input, options)).expect("transform");
        image::load_from_memory(&result.artifact.bytes)
            .expect("decode output")
            .to_rgba8()
    }

    #[rstest]
    #[case::single_axis(TransformOptions { width: Some(5), ..TransformOptions::default() })]
    #[case::enlarge(TransformOptions { width: Some(40), ..TransformOptions::default() })]
    #[case::fill(TransformOptions { width: Some(5), height: Some(7), fit: Some(Fit::Fill), ..TransformOptions::default() })]
    #[case::inside(TransformOptions { width: Some(5), height: Some(7), fit: Some(Fit::Inside), ..TransformOptions::default() })]
    #[case::contain(TransformOptions { width: Some(5), height: Some(7), fit: Some(Fit::Contain), ..TransformOptions::default() })]
    #[case::cover(TransformOptions { width: Some(5), height: Some(7), fit: Some(Fit::Cover), ..TransformOptions::default() })]
    #[case::blur(TransformOptions { blur: Some(2.0), ..TransformOptions::default() })]
    #[case::sharpen(TransformOptions { sharpen: Some(2.0), ..TransformOptions::default() })]
    fn the_color_of_a_transparent_pixel_does_not_change_the_output(
        #[case] options: TransformOptions,
    ) {
        let black = transform_with_hidden_color([0, 0, 0], options.clone());
        let green = transform_with_hidden_color([0, 255, 0], options.clone());
        assert_eq!(black, green);

        // One visible color went in, so every pixel that can be seen still has it. A pixel
        // of low alpha holds its color coarsely, so those are left out. The unsharp mask
        // leaves a channel alone when it differs by a level or less, which at half alpha is
        // two levels of the color.
        let tolerance = if options.sharpen.is_some() { 2 } else { 1 };
        for (x, y, pixel) in green.enumerate_pixels().filter(|(_, _, p)| p[3] >= 32) {
            for (channel, expected) in [200, 60, 90].into_iter().enumerate() {
                assert!(
                    pixel[channel].abs_diff(expected) <= tolerance,
                    "{pixel:?} at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn an_opaque_image_is_resampled_as_before() {
        let source = DynamicImage::ImageRgba8(RgbaImage::from_fn(9, 9, |x, y| {
            Rgba([(x * 28) as u8, (y * 28) as u8, ((x * y) * 3) as u8, 255])
        }));
        assert_eq!(
            resize_image(source.clone(), 4, 5),
            source.resize_exact(4, 5, image::imageops::FilterType::Lanczos3)
        );
        assert_eq!(blur_image(source.clone(), 1.5), source.blur(1.5));
        assert_eq!(sharpen_image(source.clone(), 1.5), source.unsharpen(1.5, 1));
    }

    #[test]
    fn premultiplying_a_visible_pixel_can_be_undone() {
        for alpha in 1..=u8::MAX {
            for color in 0..=u8::MAX {
                let pixel = Rgba([color, 255 - color, 0, alpha]);
                let restored = from_premultiplied16(to_premultiplied16(pixel));
                // At an alpha of 1 a color level is half a step, so it can be off by one.
                let tolerance = u8::from(alpha == 1);
                for channel in 0..4 {
                    assert!(
                        restored[channel].abs_diff(pixel[channel]) <= tolerance,
                        "{pixel:?} came back as {restored:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn transform_raster_adds_alpha_when_contain_padding_is_transparent() {
        // Padding an opaque image into a wider box with the default transparent fill is a
        // case where the operation genuinely requires an alpha channel.
        let input = opaque_rgb_png_artifact(8, 4);
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Png),
                width: Some(16),
                height: Some(16),
                fit: Some(Fit::Contain),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(encoded_png_has_alpha(&result.artifact.bytes));
        assert_eq!(result.artifact.metadata.has_alpha, Some(true));
    }

    #[test]
    fn transform_raster_keeps_opaque_output_when_contain_padding_is_opaque() {
        let input = opaque_rgb_png_artifact(8, 4);
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Png),
                width: Some(16),
                height: Some(16),
                fit: Some(Fit::Contain),
                background: Some(Rgba8 {
                    r: 255,
                    g: 255,
                    b: 255,
                    a: 255,
                }),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(!encoded_png_has_alpha(&result.artifact.bytes));
        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
    }

    #[test]
    fn transform_raster_keeps_opaque_bmp_output_without_alpha() {
        let input = opaque_rgb_png_artifact(8, 8);
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Bmp),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
        let round_tripped =
            sniff_artifact(RawArtifact::new(result.artifact.bytes, None)).expect("sniff output");
        assert_eq!(round_tripped.metadata.has_alpha, Some(false));
    }

    #[test]
    fn transform_raster_keeps_opaque_webp_output_without_alpha() {
        let input = opaque_rgb_png_artifact(8, 8);
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Webp),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.has_alpha, Some(false));
        let round_tripped =
            sniff_artifact(RawArtifact::new(result.artifact.bytes, None)).expect("sniff output");
        assert_eq!(round_tripped.metadata.has_alpha, Some(false));
    }

    // Regression test for https://github.com/nao1215/truss/issues/252: the limit was
    // computed against the *source* height when only --width was given, so a single
    // oversized dimension slipped through and allocated a gigapixel buffer.
    #[test]
    fn output_pixel_limit_uses_aspect_scaled_height_when_only_width_is_given() {
        use super::check_output_pixel_limit;

        let image =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([0, 0, 0, 255])));
        // A square source scaled to width 10000 also becomes 10000 tall: 100 Mpx > 67_108_864.
        let err = check_output_pixel_limit(&image, Some(10000), None, None, false, MediaType::Png)
            .unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
        assert!(err.to_string().contains("100000000"));
    }

    #[test]
    fn output_pixel_limit_uses_aspect_scaled_width_when_only_height_is_given() {
        use super::check_output_pixel_limit;

        let image =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([0, 0, 0, 255])));
        let err = check_output_pixel_limit(&image, None, Some(10000), None, false, MediaType::Png)
            .unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
        assert!(err.to_string().contains("100000000"));
    }

    #[test]
    fn output_pixel_limit_accepts_aspect_scaled_single_dimension_within_limit() {
        use super::check_output_pixel_limit;

        // A 4:1 source scaled to width 8192 becomes 8192x2048 = 16_777_216 pixels.
        let image =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 4, Rgba([0, 0, 0, 255])));
        check_output_pixel_limit(&image, Some(8192), None, None, false, MediaType::Png).unwrap();
    }

    #[test]
    fn transform_rejects_oversized_output_from_width_only_resize() {
        let input = png_artifact(16, 16, Rgba([10, 20, 30, 255]));
        let err = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                width: Some(10000),
                ..TransformOptions::default()
            },
        ))
        .unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
        assert!(err.to_string().contains("output image"));
    }

    #[test]
    fn transform_rejects_oversized_output_from_height_only_resize() {
        let input = png_artifact(16, 16, Rgba([10, 20, 30, 255]));
        let err = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                height: Some(10000),
                ..TransformOptions::default()
            },
        ))
        .unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
        assert!(err.to_string().contains("output image"));
    }

    #[test]
    fn keep_metadata_retains_xmp_iptc_for_jpeg_output() {
        use super::extract_retained_metadata;

        let artifact = jpeg_with_xmp_iptc();

        let (retained, warnings) =
            extract_retained_metadata(&artifact, MetadataPolicy::KeepAll, false, MediaType::Jpeg)
                .expect("should not error");

        // For JPEG output, XMP and IPTC are retained (injected post-encode), no warnings.
        assert!(
            warnings.is_empty(),
            "expected no warnings, got: {warnings:?}"
        );

        let metadata = retained.expect("metadata should be retained");
        assert!(metadata.xmp_metadata.is_some(), "XMP should be retained");
        assert!(metadata.iptc_metadata.is_some(), "IPTC should be retained");
    }

    #[test]
    fn keep_metadata_drops_iptc_for_png_output_with_warning() {
        use super::extract_retained_metadata;
        use crate::core::{MetadataKind, TransformWarning};

        let artifact = jpeg_with_xmp_iptc();

        let (retained, warnings) =
            extract_retained_metadata(&artifact, MetadataPolicy::KeepAll, false, MediaType::Png)
                .expect("should not error");

        // PNG supports XMP via iTXt but not IPTC.
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0],
            TransformWarning::MetadataDropped(MetadataKind::Iptc)
        );

        let metadata = retained.expect("metadata should be retained");
        assert!(
            metadata.xmp_metadata.is_some(),
            "XMP should be retained for PNG"
        );
        assert!(
            metadata.iptc_metadata.is_none(),
            "IPTC should be dropped for PNG"
        );
    }

    #[test]
    fn keep_metadata_retains_xmp_but_drops_iptc_for_webp_output() {
        use super::extract_retained_metadata;
        use crate::core::{MetadataKind, TransformWarning};

        let artifact = jpeg_with_xmp_iptc();

        let (retained, warnings) =
            extract_retained_metadata(&artifact, MetadataPolicy::KeepAll, false, MediaType::Webp)
                .expect("should not error");

        // XMP rides in an `XMP ` RIFF chunk; IPTC has no WebP container chunk.
        let metadata = retained.expect("metadata should be retained");
        assert!(metadata.xmp_metadata.is_some());
        assert!(metadata.iptc_metadata.is_none());
        assert_eq!(
            warnings,
            vec![TransformWarning::MetadataDropped(MetadataKind::Iptc)]
        );
    }

    #[test]
    fn keep_metadata_no_warnings_when_no_xmp_iptc() {
        use super::extract_retained_metadata;

        let artifact = jpeg_artifact_with_metadata(4, 3, Some(6), None);
        let (_, warnings) =
            extract_retained_metadata(&artifact, MetadataPolicy::KeepAll, false, MediaType::Jpeg)
                .expect("should succeed");

        assert!(warnings.is_empty());
    }

    #[test]
    fn strip_metadata_produces_no_warnings() {
        use super::extract_retained_metadata;

        let artifact = jpeg_artifact_with_metadata(4, 3, Some(6), None);
        let (retained, warnings) =
            extract_retained_metadata(&artifact, MetadataPolicy::StripAll, false, MediaType::Jpeg)
                .expect("should succeed");

        assert!(retained.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn check_deadline_accepts_within_limit() {
        use super::check_deadline;
        use std::time::Duration;

        check_deadline(Duration::from_secs(29), Duration::from_secs(30), "decode").unwrap();
    }

    #[test]
    fn check_deadline_rejects_exceeded() {
        use super::check_deadline;
        use std::time::Duration;

        let err =
            check_deadline(Duration::from_secs(31), Duration::from_secs(30), "decode").unwrap_err();
        assert!(matches!(err, TransformError::LimitExceeded(_)));
        assert!(err.to_string().contains("decode"));
        assert!(err.to_string().contains("30s"));
    }

    /// The order the pixel stages run in is written down once.
    ///
    /// Two copies of one order is the shape that produced #465 and #466: a stage was correct
    /// in the raster copy and wrong in the SVG one, and the code read as correct in both
    /// places. The stage functions are private to this module, so the compiler already keeps
    /// the SVG codec from calling them; what it cannot keep out is a second spelling of a
    /// stage that `image` offers as a method. This asks the source, because a duplicated
    /// order is only visible there.
    #[test]
    fn the_pipeline_stage_order_lives_in_one_place() {
        let svg = include_str!("svg.rs");

        assert!(
            svg.contains("raster::apply_pixel_stages("),
            "the SVG codec no longer reaches the pixel stages through the shared entry point"
        );
        for stage in [".blur(", ".unsharpen(", ".grayscale("] {
            assert!(
                !svg.contains(stage),
                "`{stage}` is applied in svg.rs; the stage order belongs to apply_pixel_stages alone"
            );
        }
    }

    #[test]
    fn transform_with_deadline_succeeds_for_small_image() {
        use std::time::Duration;

        let input = png_artifact(2, 2, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            input,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                deadline: Some(Duration::from_secs(30)),
                ..TransformOptions::default()
            },
        ))
        .unwrap();
        assert_eq!(result.artifact.media_type, MediaType::Jpeg);
    }

    #[test]
    fn inject_jpeg_xmp_inserts_app1_segment() {
        use super::inject_jpeg_xmp;

        let image = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 80)
            .write_image(&image, 2, 2, ColorType::Rgb8.into())
            .expect("encode jpeg");

        let xmp_payload = b"<x:xmpmeta>hello</x:xmpmeta>";
        let result = inject_jpeg_xmp(&jpeg_bytes, xmp_payload).expect("inject XMP");

        // Verify the output starts with SOI + APP1 marker
        assert_eq!(&result[..2], &[0xFF, 0xD8]);
        assert_eq!(&result[2..4], &[0xFF, 0xE1]);

        // Verify the XMP namespace is present
        let xmp_ns = b"http://ns.adobe.com/xap/1.0/\0";
        assert!(result.windows(xmp_ns.len()).any(|w| w == xmp_ns));

        // Verify the output is still a valid JPEG
        image::load_from_memory_with_format(&result, ImageFormat::Jpeg)
            .expect("injected JPEG should still decode");
    }

    #[test]
    fn inject_jpeg_iptc_inserts_app13_segment() {
        use super::inject_jpeg_iptc;

        let image = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 80)
            .write_image(&image, 2, 2, ColorType::Rgb8.into())
            .expect("encode jpeg");

        let iptc_payload = b"\x1c\x02\x00\x00\x02OK";
        let result = inject_jpeg_iptc(&jpeg_bytes, iptc_payload).expect("inject IPTC");

        // Verify SOI + APP13 marker
        assert_eq!(&result[..2], &[0xFF, 0xD8]);
        assert_eq!(&result[2..4], &[0xFF, 0xED]);

        // Verify Photoshop namespace and 8BIM marker
        assert!(
            result
                .windows(b"Photoshop 3.0\0".len())
                .any(|w| w == b"Photoshop 3.0\0")
        );
        assert!(result.windows(b"8BIM".len()).any(|w| w == b"8BIM"));

        // Verify the output is still a valid JPEG
        image::load_from_memory_with_format(&result, ImageFormat::Jpeg)
            .expect("injected JPEG should still decode");
    }

    #[test]
    fn inject_png_xmp_inserts_itxt_chunk() {
        use super::inject_png_xmp;

        let image = RgbaImage::from_pixel(2, 2, Rgba([10, 20, 30, 255]));
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&image, 2, 2, ColorType::Rgba8.into())
            .expect("encode png");

        let xmp_payload = b"<x:xmpmeta>hello</x:xmpmeta>";
        let result = inject_png_xmp(&png_bytes, xmp_payload).expect("inject XMP into PNG");

        // Verify the XMP keyword is present
        assert!(
            result
                .windows(b"XML:com.adobe.xmp".len())
                .any(|w| w == b"XML:com.adobe.xmp")
        );

        // Verify the iTXt chunk type is present
        assert!(result.windows(b"iTXt".len()).any(|w| w == b"iTXt"));

        // Verify the output is still a valid PNG
        image::load_from_memory_with_format(&result, ImageFormat::Png)
            .expect("injected PNG should still decode");
    }

    #[test]
    fn inject_jpeg_xmp_rejects_non_jpeg() {
        use super::inject_jpeg_xmp;

        let result = inject_jpeg_xmp(b"not a jpeg", b"<xmp/>");
        assert!(result.is_err());
    }

    #[test]
    fn inject_png_xmp_rejects_non_png() {
        use super::inject_png_xmp;

        let result = inject_png_xmp(b"not a png", b"<xmp/>");
        assert!(result.is_err());
    }

    #[test]
    fn inject_jpeg_xmp_rejects_oversized_payload() {
        use super::inject_jpeg_xmp;

        let image = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 80)
            .write_image(&image, 2, 2, ColorType::Rgb8.into())
            .expect("encode jpeg");

        // Create a payload that exceeds the 64KB APP segment limit
        let oversized = vec![0u8; 70_000];
        let result = inject_jpeg_xmp(&jpeg_bytes, &oversized);
        assert!(result.is_err());
    }

    #[test]
    fn transform_raster_round_trips_xmp_in_jpeg() {
        use crate::core::{MetadataKind, TransformWarning};
        let artifact = jpeg_with_xmp_iptc();
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                strip_metadata: false,
                format: Some(MediaType::Jpeg),
                ..TransformOptions::default()
            },
        ))
        .expect("keep-metadata transform");

        // XMP should be present in the output JPEG
        let xmp_ns = b"http://ns.adobe.com/xap/1.0/\0";
        assert!(
            result
                .artifact
                .bytes
                .windows(xmp_ns.len())
                .any(|w| w == xmp_ns),
            "XMP namespace should be present in output JPEG"
        );

        // No XMP/IPTC dropped warnings should be present
        assert!(
            !result
                .warnings
                .iter()
                .any(|w| matches!(w, TransformWarning::MetadataDropped(MetadataKind::Xmp))),
            "should not have XMP dropped warning"
        );
    }

    #[test]
    fn transform_raster_round_trips_xmp_in_png() {
        use crate::core::{MetadataKind, TransformWarning};
        let artifact = jpeg_with_xmp_iptc();
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                strip_metadata: false,
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .expect("keep-metadata transform to PNG");

        // XMP should be present in the output PNG via iTXt chunk
        assert!(
            result
                .artifact
                .bytes
                .windows(b"XML:com.adobe.xmp".len())
                .any(|w| w == b"XML:com.adobe.xmp"),
            "XMP keyword should be present in output PNG"
        );

        // IPTC should be dropped (no PNG embedding) — warning present
        assert!(
            result
                .warnings
                .iter()
                .any(|w| matches!(w, TransformWarning::MetadataDropped(MetadataKind::Iptc))),
            "should have IPTC dropped warning for PNG output"
        );
    }

    #[test]
    fn transform_raster_can_convert_png_to_bmp() {
        let artifact = png_artifact(4, 3, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Bmp),
                ..TransformOptions::default()
            },
        ))
        .expect("convert png to bmp");

        assert_eq!(result.artifact.media_type, MediaType::Bmp);
        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(3));
        // BMP output starts with "BM" signature
        assert_eq!(&result.artifact.bytes[0..2], b"BM");
    }

    #[test]
    fn transform_raster_can_convert_bmp_to_png() {
        // First create a BMP artifact from a PNG
        let png = png_artifact(4, 3, Rgba([10, 20, 30, 255]));
        let bmp_result = transform_raster(TransformRequest::new(
            png,
            TransformOptions {
                format: Some(MediaType::Bmp),
                ..TransformOptions::default()
            },
        ))
        .expect("create bmp");

        // Now convert BMP back to PNG
        let bmp_artifact =
            crate::sniff_artifact(crate::RawArtifact::new(bmp_result.artifact.bytes, None))
                .expect("sniff bmp");
        assert_eq!(bmp_artifact.media_type, MediaType::Bmp);

        let result = transform_raster(TransformRequest::new(
            bmp_artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .expect("convert bmp to png");

        assert_eq!(result.artifact.media_type, MediaType::Png);
        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(3));
    }

    #[test]
    fn transform_raster_can_resize_bmp() {
        let png = png_artifact(8, 4, Rgba([10, 20, 30, 255]));
        let bmp_result = transform_raster(TransformRequest::new(
            png,
            TransformOptions {
                format: Some(MediaType::Bmp),
                ..TransformOptions::default()
            },
        ))
        .expect("create bmp");

        let bmp_artifact =
            crate::sniff_artifact(crate::RawArtifact::new(bmp_result.artifact.bytes, None))
                .expect("sniff bmp");

        let result = transform_raster(TransformRequest::new(
            bmp_artifact,
            TransformOptions {
                width: Some(4),
                format: Some(MediaType::Bmp),
                ..TransformOptions::default()
            },
        ))
        .expect("resize bmp");

        assert_eq!(result.artifact.metadata.width, Some(4));
        assert_eq!(result.artifact.metadata.height, Some(2));
    }

    #[test]
    fn transform_raster_applies_blur() {
        // Use a non-uniform image so blur actually changes pixel values.
        let mut image = RgbaImage::from_pixel(8, 8, Rgba([255, 255, 255, 255]));
        for y in 0..4 {
            for x in 0..4 {
                image.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 8, 8, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(8),
                height: Some(8),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                blur: Some(2.0),
                ..TransformOptions::default()
            },
        ))
        .expect("blur transform");

        assert_eq!(result.artifact.metadata.width, Some(8));
        assert_eq!(result.artifact.metadata.height, Some(8));

        // After blur, the sharp edge should be smoothed: a pixel near the
        // boundary is neither pure black nor pure white.
        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output");
        let edge_pixel = output.get_pixel(4, 4);
        assert!(
            edge_pixel[0] > 0 && edge_pixel[0] < 255,
            "expected blurred edge pixel to be a mid-tone, got r={}",
            edge_pixel[0]
        );
    }

    // ── resize: fit modes and the enlargement policy ──────────────────────────
    //
    // These drive `resolved_output_dimensions`, which is both what the pipeline resizes to
    // and what the output pixel limit measures, so a divergence between the reported and
    // the produced size cannot hide. The pixel-level consequences (padding, cropping) are
    // asserted separately below through `transform_raster`.

    fn output_size(
        source: (u32, u32),
        width: Option<u32>,
        height: Option<u32>,
        fit: Option<Fit>,
        without_enlargement: bool,
    ) -> (u32, u32) {
        resolved_output_dimensions(source, width, height, fit, without_enlargement)
    }

    #[test]
    fn inside_fits_a_landscape_image_without_padding() {
        // The case from https://github.com/nao1215/truss/issues/312: 640x427 bounded by
        // 200x200 is 200x133, not a 200x200 letterbox.
        assert_eq!(
            output_size((640, 427), Some(200), Some(200), Some(Fit::Inside), false),
            (200, 133)
        );
    }

    #[test]
    fn inside_fits_a_portrait_image_within_both_bounds() {
        let (w, h) = output_size((300, 900), Some(200), Some(200), Some(Fit::Inside), false);
        assert!(
            w <= 200 && h <= 200,
            "inside must not exceed either bound, got {w}x{h}"
        );
        // The constrained axis reaches the bound exactly; the other follows the ratio.
        assert_eq!((w, h), (67, 200));
    }

    #[test]
    fn contain_always_reports_the_requested_box() {
        // Same source and box as the inside case: contain pads that 200x133 out to 200x200.
        assert_eq!(
            output_size((640, 427), Some(200), Some(200), Some(Fit::Contain), false),
            (200, 200)
        );
        // Contain is the default when no fit is named.
        assert_eq!(
            output_size((640, 427), Some(200), Some(200), None, false),
            (200, 200)
        );
    }

    #[test]
    fn cover_and_fill_still_report_the_requested_box() {
        assert_eq!(
            output_size((640, 427), Some(200), Some(200), Some(Fit::Cover), false),
            (200, 200)
        );
        assert_eq!(
            output_size((640, 427), Some(200), Some(200), Some(Fit::Fill), false),
            (200, 200)
        );
    }

    #[test]
    fn enlargement_is_allowed_by_default() {
        for fit in [Fit::Inside, Fit::Contain, Fit::Cover, Fit::Fill] {
            assert_eq!(
                output_size((16, 16), Some(200), Some(200), Some(fit), false),
                (200, 200),
                "{fit:?} should enlarge a small source when not told otherwise"
            );
        }
        // A single-axis request enlarges too.
        assert_eq!(
            output_size((16, 16), Some(200), None, None, false),
            (200, 200)
        );
    }

    #[test]
    fn without_enlargement_stops_a_small_source_from_growing() {
        // Inside, cover, and fill report the content size, so all three stay at the source.
        for fit in [Fit::Inside, Fit::Cover, Fit::Fill] {
            assert_eq!(
                output_size((16, 16), Some(200), Some(200), Some(fit), true),
                (16, 16),
                "{fit:?} should leave a smaller source alone"
            );
        }
        // Contain still pads out to the requested box; only the content stops growing.
        assert_eq!(
            output_size((16, 16), Some(200), Some(200), Some(Fit::Contain), true),
            (200, 200)
        );
        // Single-axis requests honour it on both axes.
        assert_eq!(output_size((16, 16), Some(200), None, None, true), (16, 16));
        assert_eq!(output_size((16, 16), None, Some(200), None, true), (16, 16));
    }

    /// A source smaller than the box on one axis only, which is where `cover` surprises.
    ///
    /// The mode returns the box intersected with the source, so the output can have a
    /// ratio the source never had: 100x50 asked for 200x40 comes back 100x40. That is what
    /// `docs/pipeline.md` describes, against a table that says `cover` is exactly the box.
    #[test]
    fn cover_without_enlargement_returns_the_box_intersected_with_the_source() {
        assert_eq!(
            output_size((100, 50), Some(200), Some(40), Some(Fit::Cover), true),
            (100, 40)
        );
        assert_eq!(
            output_size((100, 50), Some(40), Some(200), Some(Fit::Cover), true),
            (40, 50)
        );
        // The box is reached on both axes when the source is large enough for it.
        assert_eq!(
            output_size((300, 100), Some(200), Some(40), Some(Fit::Cover), true),
            (200, 40)
        );
        // Contain answers the same three requests with the box, which is the contrast.
        for (w, h) in [(200, 40), (40, 200)] {
            assert_eq!(
                output_size((100, 50), Some(w), Some(h), Some(Fit::Contain), true),
                (w, h)
            );
        }
    }

    #[test]
    fn without_enlargement_does_not_shrink_what_already_fits() {
        // A source larger than the box is still reduced; the flag only removes upscaling.
        assert_eq!(
            output_size((640, 427), Some(200), Some(200), Some(Fit::Inside), true),
            (200, 133)
        );
        assert_eq!(
            output_size((640, 427), Some(200), None, None, true),
            (200, 133)
        );
    }

    #[test]
    fn single_axis_resize_derives_the_other_from_the_aspect_ratio() {
        assert_eq!(
            output_size((640, 427), Some(200), None, None, false),
            (200, 133)
        );
        assert_eq!(
            output_size((640, 427), None, Some(200), None, false),
            (300, 200)
        );
        // No axis at all is a passthrough, whatever the flags say.
        assert_eq!(output_size((640, 427), None, None, None, true), (640, 427));
    }

    #[test]
    fn transform_raster_inside_adds_no_padding() {
        // 16x8 solid red. Bounded by 8x8, inside gives 8x4 with no transparent bars; contain
        // gives 8x8 with them. Asserting the pixels is what separates the two modes, since
        // both agree the content is 8x4.
        let image = RgbaImage::from_pixel(16, 8, Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 16, 8, ColorType::Rgba8.into())
            .expect("encode png");

        let run = |fit: Fit| -> RgbaImage {
            let artifact = Artifact::new(
                bytes.clone(),
                MediaType::Png,
                ArtifactMetadata {
                    width: Some(16),
                    height: Some(8),
                    frame_count: 1,
                    duration: None,
                    has_alpha: Some(false),
                    orientation: None,
                },
            );
            let result = transform_raster(TransformRequest::new(
                artifact,
                TransformOptions {
                    width: Some(8),
                    height: Some(8),
                    fit: Some(fit),
                    ..TransformOptions::default()
                },
            ))
            .expect("resize");
            image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
                .expect("decode output")
                .to_rgba8()
        };

        let inside = run(Fit::Inside);
        assert_eq!(inside.dimensions(), (8, 4));
        assert!(
            inside.pixels().all(|pixel| pixel[3] == 255),
            "inside must not introduce transparent padding"
        );

        let contain = run(Fit::Contain);
        assert_eq!(contain.dimensions(), (8, 8));
        assert_eq!(
            contain.get_pixel(0, 0)[3],
            0,
            "contain pads the difference in aspect ratio"
        );
    }

    #[test]
    fn transform_raster_without_enlargement_leaves_a_small_source_untouched() {
        let mut image = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 255, 255]));
        image.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 4, 4, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(4),
                height: Some(4),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                width: Some(64),
                height: Some(64),
                fit: Some(Fit::Inside),
                without_enlargement: true,
                ..TransformOptions::default()
            },
        ))
        .expect("resize");

        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();
        assert_eq!(output.dimensions(), (4, 4));
        // Skipping the resize entirely also means the pixels are untouched, not resampled
        // back to the same size.
        assert_eq!(*output.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(*output.get_pixel(3, 3), Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn rotated_bounding_box_grows_to_hold_the_whole_image() {
        // A quarter turn just swaps the axes.
        assert_eq!(rotated_bounding_box(16, 8, 90), (8, 16));
        assert_eq!(rotated_bounding_box(16, 8, 180), (16, 8));
        // 45 degrees needs sqrt(2)/2 of each side on both axes: (16+8)*0.7071 = 16.97.
        assert_eq!(rotated_bounding_box(16, 8, 45), (17, 17));
        // A degenerate 1-pixel input never collapses to zero.
        assert_eq!(rotated_bounding_box(1, 1, 45), (2, 2));
    }

    #[test]
    fn rotation_pixel_limit_is_checked_before_allocation() {
        // The input budget is larger than the output one, so a legal input can rotate into
        // an illegal output. This is dimensions-only so the test never allocates.
        let error = check_rotated_pixel_limit(9_000, 9_000, 45)
            .expect_err("a 45 degree turn of 9000x9000 should exceed the output budget");

        match error {
            TransformError::LimitExceeded(message) => {
                assert!(
                    message.contains("rotating 9000x9000 by 45 degrees"),
                    "the error should name the request, got: {message}"
                );
            }
            other => panic!("expected LimitExceeded, got: {other}"),
        }

        // The same angle is fine on a source small enough that the grown canvas still fits.
        assert_eq!(
            check_rotated_pixel_limit(4_000, 4_000, 45).expect("a smaller source fits"),
            (5_657, 5_657)
        );
    }

    #[test]
    fn transform_raster_rotates_by_an_arbitrary_angle() {
        // 16x8, red on the left half and blue on the right.
        let mut image = RgbaImage::from_pixel(16, 8, Rgba([0, 0, 255, 255]));
        for y in 0..8 {
            for x in 0..8 {
                image.put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 16, 8, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(16),
                height: Some(8),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                rotate: Rotation::from_degrees(45),
                ..TransformOptions::default()
            },
        ))
        .expect("45 degree rotation");

        assert_eq!(result.artifact.metadata.width, Some(17));
        assert_eq!(result.artifact.metadata.height, Some(17));

        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();

        // Clockwise: the left half swings up and to the left, the right half down and right.
        // Getting the sign wrong would swap these two, which a size assertion cannot catch.
        let upper_left = output.get_pixel(4, 4);
        let lower_right = output.get_pixel(12, 12);
        assert!(
            upper_left[0] > upper_left[2],
            "the left half should land upper-left, got {upper_left:?}"
        );
        assert!(
            lower_right[2] > lower_right[0],
            "the right half should land lower-right, got {lower_right:?}"
        );
        // The exposed corner takes the default background, which is transparent for PNG.
        assert_eq!(output.get_pixel(0, 0)[3], 0, "corner should be transparent");
    }

    #[test]
    fn arbitrary_rotation_fills_corners_with_the_requested_background() {
        let image = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 8, 8, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(8),
                height: Some(8),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                rotate: Rotation::from_degrees(30),
                background: Some(Rgba8 {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                ..TransformOptions::default()
            },
        ))
        .expect("30 degree rotation with a background");

        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();
        assert_eq!(
            *output.get_pixel(0, 0),
            Rgba([255, 0, 0, 255]),
            "the exposed corner should take the requested background"
        );
    }

    #[test]
    fn quarter_turns_stay_pixel_exact() {
        // Two 90 degree turns must equal one 180 degree turn to the byte. If the quarter
        // turn ever fell through to the resampling path this would drift.
        let mut image = RgbaImage::from_pixel(6, 4, Rgba([0, 0, 255, 255]));
        image.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        image.put_pixel(5, 3, Rgba([0, 255, 0, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 6, 4, ColorType::Rgba8.into())
            .expect("encode png");

        let rotate = |degrees: i32, source: Vec<u8>| -> Vec<u8> {
            let artifact = Artifact::new(
                source,
                MediaType::Png,
                ArtifactMetadata {
                    width: None,
                    height: None,
                    frame_count: 1,
                    duration: None,
                    has_alpha: Some(false),
                    orientation: None,
                },
            );
            transform_raster(TransformRequest::new(
                artifact,
                TransformOptions {
                    rotate: Rotation::from_degrees(degrees),
                    ..TransformOptions::default()
                },
            ))
            .expect("rotate")
            .artifact
            .bytes
        };

        let twice = rotate(90, rotate(90, bytes.clone()));
        let once = rotate(180, bytes);
        assert_eq!(twice, once, "90 + 90 must equal 180 exactly");
    }

    #[test]
    fn negative_and_wrapped_rotations_agree() {
        let image = RgbaImage::from_pixel(5, 3, Rgba([12, 34, 56, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 5, 3, ColorType::Rgba8.into())
            .expect("encode png");

        let rotate = |degrees: i32| -> Vec<u8> {
            let artifact = Artifact::new(
                bytes.clone(),
                MediaType::Png,
                ArtifactMetadata {
                    width: None,
                    height: None,
                    frame_count: 1,
                    duration: None,
                    has_alpha: Some(false),
                    orientation: None,
                },
            );
            transform_raster(TransformRequest::new(
                artifact,
                TransformOptions {
                    rotate: Rotation::from_degrees(degrees),
                    ..TransformOptions::default()
                },
            ))
            .expect("rotate")
            .artifact
            .bytes
        };

        assert_eq!(rotate(-90), rotate(270));
        assert_eq!(rotate(370), rotate(10));
        assert_eq!(rotate(-360), rotate(0));
    }

    #[test]
    fn transform_raster_applies_grayscale() {
        // Distinct hues so a channel-collapsing bug is visible: pure red and pure blue
        // have different luminance under Rec. 601, so they must not map to the same gray.
        let mut image = RgbaImage::from_pixel(2, 1, Rgba([255, 0, 0, 255]));
        image.put_pixel(1, 0, Rgba([0, 0, 255, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 2, 1, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(2),
                height: Some(1),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                grayscale: true,
                ..TransformOptions::default()
            },
        ))
        .expect("grayscale transform");

        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();

        for (x, pixel) in output.pixels().enumerate() {
            assert!(
                pixel[0] == pixel[1] && pixel[1] == pixel[2],
                "pixel {x} is not neutral gray: {pixel:?}"
            );
        }
        assert_ne!(
            output.get_pixel(0, 0)[0],
            output.get_pixel(1, 0)[0],
            "red and blue must map to different luminance values"
        );
    }

    #[test]
    fn transform_raster_grayscale_preserves_alpha() {
        let mut image = RgbaImage::from_pixel(2, 1, Rgba([255, 0, 0, 128]));
        image.put_pixel(1, 0, Rgba([0, 255, 0, 0]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 2, 1, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(2),
                height: Some(1),
                frame_count: 1,
                duration: None,
                has_alpha: Some(true),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                grayscale: true,
                ..TransformOptions::default()
            },
        ))
        .expect("grayscale transform");

        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();
        assert_eq!(
            output.get_pixel(0, 0)[3],
            128,
            "alpha must survive grayscale"
        );
        assert_eq!(output.get_pixel(1, 0)[3], 0, "alpha must survive grayscale");
    }

    #[test]
    fn grayscale_disables_lossless_passthrough() {
        // A lossless PNG->PNG optimize with no other operation normally short-circuits
        // before the pipeline runs. grayscale must defeat that, or it is silently dropped.
        let mut image = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
        image.put_pixel(0, 0, Rgba([0, 0, 255, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, 4, 4, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(4),
                height: Some(4),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                grayscale: true,
                optimize: OptimizeMode::Lossless,
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .expect("grayscale + lossless transform");

        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();
        let pixel = output.get_pixel(1, 1);
        assert!(
            pixel[0] == pixel[1] && pixel[1] == pixel[2],
            "lossless passthrough must not skip grayscale: {pixel:?}"
        );
    }

    #[test]
    fn transform_raster_applies_sharpen() {
        // Create a blurry image by first blurring a sharp edge.
        let mut image = RgbaImage::from_pixel(8, 8, Rgba([255, 255, 255, 255]));
        for y in 0..4 {
            for x in 0..4 {
                image.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        let blurred = DynamicImage::ImageRgba8(image).blur(2.0);

        // Measure pre-sharpen contrast across the edge.
        let pre_dark = blurred.get_pixel(3, 3)[0] as i32;
        let pre_light = blurred.get_pixel(4, 3)[0] as i32;
        let pre_contrast = (pre_light - pre_dark).abs();

        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(blurred.as_bytes(), 8, 8, ColorType::Rgba8.into())
            .expect("encode png");
        let artifact = Artifact::new(
            bytes,
            MediaType::Png,
            ArtifactMetadata {
                width: Some(8),
                height: Some(8),
                frame_count: 1,
                duration: None,
                has_alpha: Some(false),
                orientation: None,
            },
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                sharpen: Some(5.0),
                ..TransformOptions::default()
            },
        ))
        .expect("sharpen transform");

        assert_eq!(result.artifact.metadata.width, Some(8));
        assert_eq!(result.artifact.metadata.height, Some(8));

        // After sharpening, the contrast across the edge should increase.
        let output = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output");
        let post_dark = output.get_pixel(3, 3)[0] as i32;
        let post_light = output.get_pixel(4, 3)[0] as i32;
        let post_contrast = (post_light - post_dark).abs();

        assert!(
            post_contrast > pre_contrast,
            "expected sharpening to increase edge contrast: pre={pre_contrast}, post={post_contrast}"
        );
    }

    #[test]
    fn transform_raster_applies_watermark() {
        let main = png_artifact(10, 10, Rgba([255, 255, 255, 255]));
        let wm = png_artifact(3, 3, Rgba([0, 0, 0, 128]));

        let mut request = TransformRequest::new(main, TransformOptions::default());
        request.watermark = Some(WatermarkInput {
            image: wm,
            position: Position::BottomRight,
            opacity: 100,
            margin: 0,
        });

        let result = transform_raster(request).expect("watermark transform");
        assert_eq!(result.artifact.metadata.width, Some(10));
        assert_eq!(result.artifact.metadata.height, Some(10));

        // Verify watermark composited by checking a pixel in the watermark region.
        let output_image =
            image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
                .expect("decode output");
        // Bottom-right corner (9,9) should be affected by the black watermark.
        let pixel = output_image.get_pixel(9, 9);
        assert!(
            pixel[0] < 255,
            "expected watermark to darken the pixel, got r={}",
            pixel[0]
        );
    }

    /// The overlay is decoded by the same codecs as the source, so its container is checked
    /// the same way before one opens it.
    #[test]
    fn a_malformed_watermark_container_is_refused() {
        let palette = include_bytes!("testdata/png_palette_crash.png");
        // A RIFF header and a VP8L chunk that declares far more bytes than follow.
        let webp = b"RIFF\x10\0\0\0WEBPVP8L\xf0\xff\xff\x7f\x2f\0\0\0";
        for (bytes, media_type) in [
            (palette.as_slice(), MediaType::Png),
            (webp.as_slice(), MediaType::Webp),
        ] {
            let overlay = Artifact::new(bytes.to_vec(), media_type, ArtifactMetadata::default());
            assert!(
                matches!(
                    super::validate_container(&overlay),
                    Err(TransformError::DecodeFailed(_))
                ),
                "{media_type:?}"
            );
            let mut request = TransformRequest::new(
                png_artifact(10, 10, Rgba([255, 255, 255, 255])),
                TransformOptions::default(),
            );
            request.watermark = Some(WatermarkInput {
                image: overlay,
                position: Position::TopLeft,
                opacity: 100,
                margin: 0,
            });
            assert!(
                matches!(
                    transform_raster(request),
                    Err(TransformError::DecodeFailed(_))
                ),
                "{media_type:?}"
            );
        }
    }

    #[test]
    fn a_watermark_that_only_fails_because_of_the_margin_says_so() {
        // A 2x2 mark fits a 4x4 output; a 4px margin on each side is what pushes it out.
        // The message used to blame the watermark image, sending the reader off to
        // shrink something that was already small enough.
        let main = png_artifact(4, 4, Rgba([255, 255, 255, 255]));
        let wm = png_artifact(2, 2, Rgba([0, 0, 0, 128]));

        let mut request = TransformRequest::new(main, TransformOptions::default());
        request.watermark = Some(WatermarkInput {
            image: wm,
            position: Position::BottomRight,
            opacity: 50,
            margin: 4,
        });

        let err = transform_raster(request).expect_err("the margin does not leave room");
        assert_eq!(
            err,
            TransformError::InvalidOptions(
                "watermark 2x2 with a 4px margin does not fit a 4x4 output".to_string()
            )
        );
    }

    #[test]
    fn transform_raster_rejects_oversized_watermark() {
        let main = png_artifact(4, 4, Rgba([255, 255, 255, 255]));
        let wm = png_artifact(5, 5, Rgba([0, 0, 0, 128]));

        let mut request = TransformRequest::new(main, TransformOptions::default());
        request.watermark = Some(WatermarkInput {
            image: wm,
            position: Position::Center,
            opacity: 50,
            margin: 0,
        });

        let err = transform_raster(request).expect_err("oversized watermark should fail");
        assert_eq!(
            err,
            TransformError::InvalidOptions(
                "watermark 5x5 with a 0px margin does not fit a 4x4 output".to_string()
            )
        );
    }

    #[test]
    fn watermark_full_width_at_top_with_margin_succeeds() {
        // A watermark as wide as the main image should be accepted at Top
        // because Top only applies margin on the Y axis.
        let main = png_artifact(10, 10, Rgba([255, 255, 255, 255]));
        let wm = png_artifact(10, 3, Rgba([0, 0, 0, 128]));

        let mut request = TransformRequest::new(main, TransformOptions::default());
        request.watermark = Some(WatermarkInput {
            image: wm,
            position: Position::Top,
            opacity: 50,
            margin: 2,
        });

        let result = transform_raster(request).expect("full-width watermark at Top should succeed");
        assert_eq!(result.artifact.metadata.width, Some(10));
    }

    #[test]
    fn watermark_full_height_at_left_with_margin_succeeds() {
        // A watermark as tall as the main image should be accepted at Left
        // because Left only applies margin on the X axis.
        let main = png_artifact(10, 10, Rgba([255, 255, 255, 255]));
        let wm = png_artifact(3, 10, Rgba([0, 0, 0, 128]));

        let mut request = TransformRequest::new(main, TransformOptions::default());
        request.watermark = Some(WatermarkInput {
            image: wm,
            position: Position::Left,
            opacity: 50,
            margin: 2,
        });

        let result =
            transform_raster(request).expect("full-height watermark at Left should succeed");
        assert_eq!(result.artifact.metadata.height, Some(10));
    }

    #[test]
    fn watermark_pixel_limit_enforced() {
        // Create a watermark artifact with fake dimensions exceeding MAX_DECODED_PIXELS.
        // We use a valid but tiny PNG, then override the metadata to claim huge dimensions.
        let main = png_artifact(4, 4, Rgba([255, 255, 255, 255]));
        let mut wm = png_artifact(2, 2, Rgba([0, 0, 0, 128]));
        // Override metadata to simulate a decompression bomb watermark.
        wm.metadata.width = Some(100_000);
        wm.metadata.height = Some(100_000);

        let mut request = TransformRequest::new(main, TransformOptions::default());
        request.watermark = Some(WatermarkInput {
            image: wm,
            position: Position::Center,
            opacity: 50,
            margin: 0,
        });

        let err = transform_raster(request).expect_err("huge watermark should be rejected");
        // The early metadata size check rejects the watermark before decode,
        // so we may get InvalidOptions (too large) instead of LimitExceeded.
        assert!(
            matches!(err, TransformError::InvalidOptions(ref msg) if msg.contains("does not fit"))
                || matches!(err, TransformError::LimitExceeded(ref msg) if msg.contains("pixels")),
            "expected InvalidOptions or LimitExceeded, got: {err}"
        );
    }

    #[test]
    fn transform_raster_applies_crop() {
        use crate::core::CropRegion;
        let artifact = png_artifact(4, 4, Rgba([10, 20, 30, 255]));
        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                crop: Some(CropRegion {
                    x: 1,
                    y: 1,
                    width: 2,
                    height: 2,
                }),
                ..TransformOptions::default()
            },
        ))
        .expect("crop should succeed");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(2));
    }

    #[test]
    fn transform_raster_rejects_crop_exceeding_bounds() {
        use crate::core::CropRegion;
        let artifact = png_artifact(4, 4, Rgba([10, 20, 30, 255]));
        let err = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                crop: Some(CropRegion {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                }),
                ..TransformOptions::default()
            },
        ))
        .expect_err("crop exceeding bounds should fail");

        assert!(
            matches!(err, TransformError::InvalidOptions(ref msg) if msg.contains("exceeds image bounds")),
            "unexpected error: {err}"
        );
    }

    // ── optimize never returns more bytes than it was given ─────────────

    /// Builds a JPEG the encoder compresses worse than Pillow-style flat encoding does.
    /// A flat-colour JPEG produced by this crate's own encoder.
    fn flat_jpeg_artifact(width: u32, height: u32) -> Artifact {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([30, 80, 200]));
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 85)
            .write_image(&image, width, height, ColorType::Rgb8.into())
            .expect("encode jpeg");
        sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff jpeg")
    }

    fn optimize_bytes(artifact: Artifact, mode: OptimizeMode) -> Vec<u8> {
        let format = artifact.media_type;
        transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(format),
                optimize: mode,
                ..TransformOptions::default()
            },
        ))
        .expect("transform")
        .artifact
        .bytes
    }

    /// A flat JPEG re-encodes larger than it started, so every mode must hand back the input.
    ///
    /// `auto` used to compare two re-encodes and never the bytes it was given, so it
    /// returned a bigger file than `lossless` did, having paid a generation loss for it.
    /// `lossy` kept doing that after `auto` and `lossless` stopped, which made the command's
    /// name wrong for the mode a caller reaches for when they want the largest reduction.
    #[rstest]
    #[case(OptimizeMode::Auto)]
    #[case(OptimizeMode::Lossless)]
    #[case(OptimizeMode::Lossy)]
    fn optimization_never_returns_more_bytes_than_the_input(#[case] mode: OptimizeMode) {
        // The synthetic images are encoded by the same encoder that would re-encode them,
        // which is the easy half of the property. `flat.jpg` came from a different encoder
        // with optimized Huffman tables, which is what a file arriving from a design tool
        // or a phone looks like, and is where a re-encode costs more than it saves.
        let mut inputs = vec![
            sniff_artifact(RawArtifact::new(FLAT_JPEG.to_vec(), None)).expect("sniff flat.jpg"),
            // The same argument in the other container the passthrough can return. The
            // lossless WebP encoder reached through the image crate is a plain one, so a
            // picture libwebp compressed well comes back from a re-encode two and a half
            // times its size.
            sniff_artifact(RawArtifact::new(LIBWEBP_LOSSLESS.to_vec(), None))
                .expect("sniff libwebp-lossless.webp"),
        ];
        for size in [32, 64, 128, 256] {
            inputs.push(flat_jpeg_artifact(size, size));
        }

        for artifact in inputs {
            let dimensions = artifact.metadata.dimensions();
            let input_length = artifact.bytes.len();

            let optimized = optimize_bytes(artifact, mode);

            assert!(
                optimized.len() <= input_length,
                "{dimensions:?}: {mode:?} produced {} bytes from {input_length}",
                optimized.len()
            );
        }
    }

    /// Naming a quality is asking for that encode, so the passthrough stands aside.
    #[test]
    fn lossy_optimization_still_re_encodes_when_a_quality_is_named() {
        let artifact = flat_jpeg_artifact(128, 128);
        let input_length = artifact.bytes.len();

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossy,
                quality: Some(98),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(
            result.artifact.bytes.len() > input_length,
            "a named quality must produce the encoder's output, not the input"
        );
    }

    /// A picture no lossy encoder scores well on: every pixel is an independent draw from
    /// a fixed-seed generator, so PSNR stays low at any quality and a target above what the
    /// cap allows is a target that cannot be met.
    fn noisy_png_artifact(size: u32) -> Artifact {
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u8
        };
        let image = RgbaImage::from_fn(size, size, |_, _| Rgba([next(), next(), next(), 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, size, size, ColorType::Rgba8.into())
            .expect("encode png");
        sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff noisy png")
    }

    fn target_shortfall(warnings: &[TransformWarning]) -> Option<(f32, u8)> {
        warnings.iter().find_map(|warning| match warning {
            TransformWarning::TargetQualityNotReached {
                achieved, quality, ..
            } => Some((*achieved, *quality)),
            _ => None,
        })
    }

    /// A quality cap that stops the search short of the target is a shortfall the caller
    /// asked to be told about, since the cap and the target came from the same command.
    #[test]
    fn lossy_optimization_warns_when_the_quality_cap_stops_short_of_the_target() {
        let result = transform_raster(TransformRequest::new(
            noisy_png_artifact(64),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossy,
                quality: Some(5),
                target_quality: Some("psnr:60".parse().expect("target")),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        let (achieved, quality) = target_shortfall(&result.warnings).expect("a shortfall warning");
        assert!(
            achieved < 60.0,
            "achieved {achieved} should be below the target"
        );
        assert_eq!(quality, 5, "the search was capped at the named quality");
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
    }

    /// With no cap the search may go to 100, and a target nothing reaches is reported at
    /// that quality. The resize keeps the input from being handed back as the answer.
    #[test]
    fn lossy_optimization_warns_when_no_quality_reaches_the_target() {
        let result = transform_raster(TransformRequest::new(
            noisy_png_artifact(64),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossy,
                width: Some(32),
                target_quality: Some("psnr:99".parse().expect("target")),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        let (achieved, quality) = target_shortfall(&result.warnings).expect("a shortfall warning");
        assert!(
            achieved < 99.0,
            "achieved {achieved} should be below the target"
        );
        assert_eq!(quality, 100);
    }

    /// `auto` keeps a named target even when meeting it costs more than the default encode:
    /// the baseline never looked at the target, so it may only win when no target was named.
    #[test]
    fn auto_optimization_keeps_a_named_target_over_a_smaller_baseline() {
        let encode = |optimize: OptimizeMode, target: Option<&str>| {
            transform_raster(TransformRequest::new(
                noisy_png_artifact(64),
                TransformOptions {
                    format: Some(MediaType::Jpeg),
                    optimize,
                    width: Some(32),
                    target_quality: target.map(|value| value.parse().expect("target")),
                    ..TransformOptions::default()
                },
            ))
            .expect("transform")
        };

        let untargeted = encode(OptimizeMode::Auto, None);
        let lossy = encode(OptimizeMode::Lossy, Some("psnr:45"));
        let auto = encode(OptimizeMode::Auto, Some("psnr:45"));

        assert!(
            lossy.artifact.bytes.len() > untargeted.artifact.bytes.len(),
            "the target must cost more than the default encode for this to say anything"
        );
        assert_eq!(
            auto.artifact.bytes.len(),
            lossy.artifact.bytes.len(),
            "auto with a named target should return the targeted encode"
        );
        assert!(
            target_shortfall(&auto.warnings).is_none(),
            "{:?}",
            auto.warnings
        );
    }

    /// A target the search does reach, the default target `auto` picks on its own, and a
    /// request the input passes through all say nothing: there is no shortfall in the
    /// first, no promise in the second, and a perfect score in the third.
    #[rstest]
    #[case::reached(OptimizeMode::Lossy, Some(5), Some("psnr:10"), None)]
    #[case::default_target(OptimizeMode::Auto, None, None, None)]
    #[case::passthrough(OptimizeMode::Lossy, None, Some("psnr:99"), Some(MediaType::Jpeg))]
    fn lossy_optimization_does_not_warn_without_a_shortfall_of_its_own(
        #[case] optimize: OptimizeMode,
        #[case] quality: Option<u8>,
        #[case] target: Option<&str>,
        #[case] passthrough_input: Option<MediaType>,
    ) {
        let artifact = match passthrough_input {
            Some(MediaType::Jpeg) => flat_jpeg_artifact(64, 64),
            _ => noisy_png_artifact(64),
        };
        let input_length = artifact.bytes.len();

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize,
                quality,
                target_quality: target.map(|value| value.parse().expect("target")),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        if passthrough_input.is_some() {
            assert_eq!(
                result.artifact.bytes.len(),
                input_length,
                "the input should have been handed back"
            );
        }
        assert!(
            target_shortfall(&result.warnings).is_none(),
            "unexpected shortfall warning: {:?}",
            result.warnings
        );
    }

    /// And never more than `lossless` would, which is the stronger statement of the same.
    #[test]
    fn auto_optimization_is_never_worse_than_lossless() {
        let artifact = flat_jpeg_artifact(128, 128);

        let auto = optimize_bytes(artifact.clone(), OptimizeMode::Auto);
        let lossless = optimize_bytes(artifact, OptimizeMode::Lossless);

        assert!(
            auto.len() <= lossless.len(),
            "auto produced {} bytes where lossless produced {}",
            auto.len(),
            lossless.len()
        );
    }

    /// The fallback must not disable the optimization for images that do compress.
    #[test]
    fn auto_optimization_still_re_encodes_when_that_is_smaller() {
        let image = image::RgbImage::from_fn(256, 256, |x, y| {
            image::Rgb([(x * 4 % 256) as u8, (y * 4 % 256) as u8, 128])
        });
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 95)
            .write_image(&image, 256, 256, ColorType::Rgb8.into())
            .expect("encode jpeg");
        let artifact = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff jpeg");
        let input_length = artifact.bytes.len();

        let optimized = optimize_bytes(artifact, OptimizeMode::Auto);

        assert!(
            optimized.len() < input_length,
            "a quality-95 gradient should compress: {} from {input_length}",
            optimized.len()
        );
    }

    /// A request that changes pixels is not eligible, so the guard leaves it alone.
    #[test]
    fn the_passthrough_guard_does_not_apply_to_a_request_that_transforms() {
        let artifact = flat_jpeg_artifact(128, 128);

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Auto,
                width: Some(32),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.width, Some(32));
    }

    /// A decode failure reads as a sentence truss wrote, not as the decoder's.
    ///
    /// The upstream `Display` names its own error classes and carries its byte counters:
    /// `Format error decoding Jpeg: I/O errors Not enough bytes, expected 162 but found 19`
    /// reached the CLI's stderr and the `detail` of the server's problem body. The assertion
    /// is the property rather than the wording, so a change to either side keeps it honest.
    #[test]
    fn a_decode_failure_reads_as_a_sentence_truss_wrote() {
        const DECODER_WORDS: [&str; 7] = [
            "Format error",
            "IoError",
            "Decoding error",
            "I/O errors",
            "The Decoder",
            "Unsupported",
            "Limits are exceeded",
        ];

        let sources: &[(&str, Vec<u8>)] = &[
            ("png", crate::test_support::flat_png(32, 32)),
            ("jpeg", flat_jpeg_artifact(32, 32).bytes),
        ];

        for (name, bytes) in sources {
            // Cut inside the image data, past the header the sniffer reads, so the failure
            // comes from the decoder rather than from truss's own container walk.
            let cut = bytes.len() * 9 / 10;
            let artifact = sniff_artifact(RawArtifact::new(bytes[..cut].to_vec(), None))
                .expect("the header still sniffs");
            let error = transform_raster(TransformRequest::new(
                artifact,
                TransformOptions {
                    format: Some(MediaType::Png),
                    ..TransformOptions::default()
                },
            ))
            .expect_err("a truncated image does not decode");

            let message = error.to_string();
            for word in DECODER_WORDS {
                assert!(
                    !message.contains(word),
                    "a truncated {name} answered with the decoder's own words: {message}"
                );
            }
            assert!(
                message.contains(*name),
                "the message should name the format, got: {message}"
            );
            assert!(
                !message.chars().any(|c| c.is_ascii_digit()),
                "the message should not carry the decoder's counters, got: {message}"
            );
        }
    }

    /// The refusal has to name the condition that fired, not the category it sits in.
    ///
    /// Converting a PNG or a WebP into JPEG asks for no transform at all, and was answered
    /// `only supported when no pixel transforms are applied`, which sends a reader looking
    /// for a flag they never passed. The real condition is that copying a JPEG's
    /// coefficients needs a JPEG to copy them from.
    #[test]
    fn a_lossless_jpeg_refusal_names_the_condition_that_fired() {
        let webp = {
            let image = RgbaImage::from_pixel(16, 16, Rgba([10, 20, 30, 255]));
            let mut bytes = Vec::new();
            WebPEncoder::new_lossless(&mut bytes)
                .encode(image.as_raw(), 16, 16, image::ExtendedColorType::Rgba8)
                .expect("encode webp");
            bytes
        };
        let sources: &[(&str, Vec<u8>)] = &[
            ("png", crate::test_support::flat_png(16, 16)),
            ("webp", webp),
        ];

        for (name, bytes) in sources {
            let artifact = sniff_artifact(RawArtifact::new(bytes.clone(), None)).expect("sniff");
            let error = transform_raster(TransformRequest::new(
                artifact,
                TransformOptions {
                    format: Some(MediaType::Jpeg),
                    optimize: OptimizeMode::Lossless,
                    ..TransformOptions::default()
                },
            ))
            .expect_err("a non-JPEG input cannot be optimized losslessly into a JPEG");

            let message = error.to_string();
            assert!(
                message.contains("jpeg input") || message.contains("JPEG input"),
                "a {name} input should be told a JPEG is needed, got: {message}"
            );
            assert!(
                !message.contains("pixel transforms"),
                "a request with no transform should not be told one was applied, got: {message}"
            );
        }
    }

    /// The never-grow guarantee has to survive a PNG that carries metadata, which is most
    /// PNGs: ImageMagick, GIMP, Photoshop, and optipng all write a text chunk. Declining to
    /// build a candidate when one is present left the re-encode standing however large it
    /// was, so a 16-colour indexed PNG came back 42 percent bigger under the default policy.
    #[test]
    fn optimizing_a_png_that_carries_metadata_does_not_grow_it() {
        for chunk in [b"tEXt", b"zTXt", b"iTXt", b"iCCP", b"eXIf"] {
            let mut bytes = noisy_indexed_png_bytes();
            let iend = bytes.len() - 12;
            let mut with_metadata = bytes.split_off(iend);
            push_png_chunk(
                &mut bytes,
                chunk,
                b"truss\0some metadata worth several bytes",
            );
            bytes.append(&mut with_metadata);
            let input_length = bytes.len();

            let artifact = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff png");
            for mode in [OptimizeMode::Auto, OptimizeMode::Lossless] {
                let optimized = optimize_bytes(artifact.clone(), mode);
                assert!(
                    optimized.len() <= input_length,
                    "{} {mode}: {input_length} became {}",
                    String::from_utf8_lossy(chunk),
                    optimized.len()
                );
                // Every optimize mode resolves to `PreserveIcc`, which keeps the profile on
                // purpose so the re-encode does not shift the colours. The other four are
                // metadata the policy removes, and they have to be gone.
                if chunk != b"iCCP" {
                    assert!(
                        !optimized
                            .windows(4)
                            .any(|window| window == chunk.as_slice()),
                        "{} {mode}: the chunk the policy strips is still there",
                        String::from_utf8_lossy(chunk)
                    );
                }
            }
        }
    }

    /// An indexed PNG has no encoder here, so it comes back as truecolour and grows.
    /// Handing back the input keeps both the size and the colour model.
    #[test]
    fn optimizing_an_indexed_png_returns_it_unchanged() {
        let artifact =
            sniff_artifact(RawArtifact::new(indexed_png_bytes(), None)).expect("sniff indexed png");
        let input = artifact.bytes.clone();

        for mode in [OptimizeMode::Auto, OptimizeMode::Lossless] {
            let optimized = optimize_bytes(artifact.clone(), mode);
            assert_eq!(
                optimized, input,
                "{mode:?} should return the indexed PNG unchanged"
            );
        }
    }

    /// A PNG carrying metadata the policy removes cannot be handed back verbatim.
    #[test]
    fn a_png_with_metadata_to_strip_is_not_passed_through() {
        let mut bytes = indexed_png_bytes();
        insert_png_text_chunk(&mut bytes, &vec![b'x'; 400]);
        let artifact = sniff_artifact(RawArtifact::new(bytes.clone(), None)).expect("sniff png");

        let optimized = optimize_bytes(artifact, OptimizeMode::Lossless);

        assert_ne!(optimized, bytes, "the comment had to be removed");
        assert!(
            !optimized
                .windows(400)
                .any(|window| window.iter().all(|byte| *byte == b'x')),
            "the stripped comment survived"
        );
    }

    /// The rule the guard applies to a PNG, stated directly rather than through an encoder
    /// size race: a file already satisfying the policy can be handed back, and one carrying
    /// metadata the policy removes cannot.
    #[test]
    fn png_metadata_policy_decides_whether_the_input_can_be_handed_back() {
        let clean = indexed_png_bytes();
        for policy in [
            MetadataPolicy::StripAll,
            MetadataPolicy::KeepAll,
            MetadataPolicy::PreserveIcc,
            MetadataPolicy::PreserveExif,
        ] {
            assert_eq!(
                png_bytes_satisfying_metadata_policy(&clean, policy),
                Some(clean.clone()),
                "a PNG with no metadata is handed back unchanged under {policy:?}"
            );
        }

        let mut with_text = indexed_png_bytes();
        insert_png_text_chunk(&mut with_text, b"a comment");
        assert_eq!(
            png_bytes_satisfying_metadata_policy(&with_text, MetadataPolicy::KeepAll),
            Some(with_text.clone()),
            "keeping everything is satisfied by anything"
        );
        for policy in [
            MetadataPolicy::StripAll,
            MetadataPolicy::PreserveIcc,
            MetadataPolicy::PreserveExif,
        ] {
            let kept = png_bytes_satisfying_metadata_policy(&with_text, policy)
                .expect("the container is walkable");
            assert_eq!(
                kept, clean,
                "{policy:?} removes the text chunk and leaves the rest alone"
            );
        }
    }

    /// A truncated PNG never reports itself as satisfying a policy, so a malformed input
    /// cannot be handed back in place of a re-encode that would have failed.
    #[test]
    fn png_metadata_policy_rejects_a_container_it_cannot_walk() {
        let mut truncated = indexed_png_bytes();
        truncated.truncate(truncated.len() - 20);

        assert_eq!(
            png_bytes_satisfying_metadata_policy(&truncated, MetadataPolicy::StripAll),
            None
        );
    }

    /// A 16-colour indexed PNG whose indices are noise, so the palette is doing real work.
    ///
    /// The flat fixture beside this one re-encodes smaller than it started, which makes the
    /// never-grow guarantee hold for the wrong reason. A picture the palette compresses and
    /// a truecolour re-encode does not is what puts the guarantee under load.
    fn noisy_indexed_png_bytes() -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&64u32.to_be_bytes());
        ihdr.extend_from_slice(&48u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 3, 0, 0, 0]);
        push_png_chunk(&mut bytes, b"IHDR", &ihdr);

        let mut palette = Vec::new();
        for index in 0..16u8 {
            palette.extend_from_slice(&[index * 17, 255 - index * 17, index * 9]);
        }
        push_png_chunk(&mut bytes, b"PLTE", &palette);

        // A fixed-seed linear congruential sequence, so the fixture is the same on every run.
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut raw = Vec::new();
        for _ in 0..48u32 {
            // The per-row filter byte, which is zero because the row is stored as it is.
            raw.extend_from_slice(&[0]);
            for _ in 0..64u32 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                raw.push(((state >> 33) % 16) as u8);
            }
        }
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        std::io::Write::write_all(&mut encoder, &raw).expect("deflate");
        push_png_chunk(
            &mut bytes,
            b"IDAT",
            &encoder.finish().expect("finish deflate"),
        );
        push_png_chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    /// A 4-colour indexed PNG, written by hand so the test carries its own fixture.
    fn indexed_png_bytes() -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        // IHDR: 64x64, bit depth 8, colour type 3 (indexed).
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&64u32.to_be_bytes());
        ihdr.extend_from_slice(&64u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 3, 0, 0, 0]);
        push_png_chunk(&mut bytes, b"IHDR", &ihdr);
        push_png_chunk(
            &mut bytes,
            b"PLTE",
            &[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
        );

        // One scanline filter byte plus 64 indices, per row.
        let mut raw = Vec::new();
        for y in 0..64u32 {
            raw.push(0);
            for x in 0..64u32 {
                raw.push(((x / 16 + y / 16) % 4) as u8);
            }
        }
        // Best compression, the way a design tool's PNG-8 export is written: the point of
        // the fixture is a file the re-encode cannot beat.
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        std::io::Write::write_all(&mut encoder, &raw).expect("deflate");
        push_png_chunk(
            &mut bytes,
            b"IDAT",
            &encoder.finish().expect("finish deflate"),
        );
        push_png_chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    fn push_png_chunk(bytes: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
        bytes.extend_from_slice(chunk_type);
        bytes.extend_from_slice(data);
        let mut crc_input = chunk_type.to_vec();
        crc_input.extend_from_slice(data);
        bytes.extend_from_slice(&png_crc32(&crc_input).to_be_bytes());
    }

    /// Inserts a `tEXt` chunk just before `IEND`.
    fn insert_png_text_chunk(bytes: &mut Vec<u8>, text: &[u8]) {
        let iend = bytes.len() - 12;
        let mut data = b"Comment\0".to_vec();
        data.extend_from_slice(text);
        let mut chunk = Vec::new();
        push_png_chunk(&mut chunk, b"tEXt", &data);
        bytes.splice(iend..iend, chunk);
    }

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    // ── Lossless optimization and the EXIF orientation tag ──────────────

    fn optimize_losslessly(
        artifact: Artifact,
        auto_orient: bool,
        strip_metadata: bool,
        preserve_exif: bool,
    ) -> Result<TransformResult, TransformError> {
        transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossless,
                auto_orient,
                strip_metadata,
                preserve_exif,
                ..TransformOptions::default()
            },
        ))
    }

    /// A JPEG whose orientation tag survives into the output optimizes losslessly.
    ///
    /// Rotating the pixels would need a decode and a re-encode, so it cannot happen here;
    /// it also does not need to. The stored pixels and the retained tag describe the same
    /// picture they described in the input.
    #[test]
    fn lossless_optimization_accepts_an_oriented_jpeg_when_the_tag_is_kept() {
        for (strip_metadata, preserve_exif) in [(false, false), (false, true)] {
            let result = optimize_losslessly(
                jpeg_artifact_with_metadata(40, 20, Some(6), None),
                true,
                strip_metadata,
                preserve_exif,
            )
            .expect("the tag survives, so nothing has to be rotated");

            let output = sniff_artifact(RawArtifact::new(result.artifact.bytes, None))
                .expect("sniff output");
            assert_eq!(
                output.metadata.orientation,
                Some(6),
                "the output must still carry the tag, or it displays rotated"
            );
            assert!(
                result.warnings.is_empty(),
                "nothing was dropped: {:?}",
                result.warnings
            );
        }
    }

    /// With the metadata stripped there is nowhere for the orientation to go, so the
    /// request is refused — and the message says what is in the way.
    #[test]
    fn lossless_optimization_refuses_an_oriented_jpeg_when_the_tag_is_stripped() {
        let error = optimize_losslessly(
            jpeg_artifact_with_metadata(40, 20, Some(6), None),
            true,
            true,
            false,
        )
        .expect_err("the orientation cannot be applied losslessly or preserved");

        let TransformError::CapabilityMissing(message) = error else {
            panic!("unexpected error: {error}");
        };
        assert!(
            message.contains("EXIF orientation (6)"),
            "the message should name the orientation: {message}"
        );
        assert!(
            !message.contains("no pixel transforms are applied"),
            "the generic message blames a transform the caller did not ask for: {message}"
        );
    }

    /// The cases that already worked keep working under every metadata policy.
    #[test]
    fn lossless_optimization_accepts_a_jpeg_with_no_orientation_to_apply() {
        for orientation in [None, Some(1)] {
            for (strip_metadata, preserve_exif) in [(true, false), (false, false), (false, true)] {
                let result = optimize_losslessly(
                    jpeg_artifact_with_metadata(40, 20, orientation, None),
                    true,
                    strip_metadata,
                    preserve_exif,
                )
                .unwrap_or_else(|error| {
                    panic!("orientation {orientation:?} should optimize: {error}")
                });
                assert!(result.warnings.is_empty(), "{:?}", result.warnings);
            }
        }
    }

    /// A real pixel transform is still refused, with the message that describes it.
    #[test]
    fn lossless_optimization_still_refuses_an_actual_pixel_transform() {
        let error = transform_raster(TransformRequest::new(
            jpeg_artifact_with_metadata(40, 20, None, None),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                optimize: OptimizeMode::Lossless,
                width: Some(20),
                ..TransformOptions::default()
            },
        ))
        .expect_err("a resize is not lossless");

        assert!(
            matches!(error, TransformError::CapabilityMissing(ref message) if message.contains("no pixel transforms are applied")),
            "unexpected error: {error}"
        );
    }

    // ── Silently dropping an EXIF orientation ───────────────────────────

    /// Leaving the pixels as stored while stripping the tag that says how to display them
    /// is a rotation. Each flag is honest on its own; the combination has to say so.
    #[test]
    fn dropping_the_orientation_with_the_pixels_as_stored_warns() {
        let result = transform_raster(TransformRequest::new(
            jpeg_artifact_with_metadata(40, 20, Some(6), None),
            TransformOptions {
                format: Some(MediaType::Png),
                auto_orient: false,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(
            result
                .warnings
                .contains(&TransformWarning::OrientationDropped { orientation: 6 }),
            "expected an orientation warning, got {:?}",
            result.warnings
        );
        // The output really is the stored size, which is what the warning is about.
        assert_eq!(result.artifact.metadata.width, Some(40));
        assert_eq!(result.artifact.metadata.height, Some(20));
    }

    /// Keeping the metadata keeps the tag, so there is nothing to warn about.
    #[test]
    fn dropping_the_orientation_does_not_warn_when_the_tag_is_kept() {
        let result = transform_raster(TransformRequest::new(
            jpeg_artifact_with_metadata(40, 20, Some(6), None),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                auto_orient: false,
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(
            !result
                .warnings
                .iter()
                .any(|warning| matches!(warning, TransformWarning::OrientationDropped { .. })),
            "unexpected warning: {:?}",
            result.warnings
        );
    }

    /// Orientation 1 and no tag at all record nothing, so nothing is lost.
    #[test]
    fn dropping_the_orientation_does_not_warn_when_there_is_nothing_to_drop() {
        for orientation in [None, Some(1)] {
            let result = transform_raster(TransformRequest::new(
                jpeg_artifact_with_metadata(40, 20, orientation, None),
                TransformOptions {
                    format: Some(MediaType::Png),
                    auto_orient: false,
                    ..TransformOptions::default()
                },
            ))
            .expect("transform");

            assert!(
                result.warnings.is_empty(),
                "orientation {orientation:?} produced {:?}",
                result.warnings
            );
        }
    }

    /// A PNG has no orientation in this pipeline, so it never warns.
    #[test]
    fn dropping_the_orientation_does_not_warn_for_a_png_input() {
        let result = transform_raster(TransformRequest::new(
            png_artifact(4, 2, Rgba([255, 0, 0, 255])),
            TransformOptions {
                format: Some(MediaType::Png),
                auto_orient: false,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    }

    /// The lossless passthrough returns early, so it needs the warning of its own.
    #[test]
    fn the_lossless_passthrough_warns_about_a_dropped_orientation() {
        let result = optimize_losslessly(
            jpeg_artifact_with_metadata(40, 20, Some(8), None),
            false,
            true,
            false,
        )
        .expect("no orientation is applied, so the passthrough is allowed");

        assert!(
            result
                .warnings
                .contains(&TransformWarning::OrientationDropped { orientation: 8 }),
            "expected an orientation warning, got {:?}",
            result.warnings
        );
    }

    // ── Declared pipeline order ─────────────────────────────────────────

    /// Rotation runs before the crop, so the crop box is checked against the rotated size.
    ///
    /// `docs/pipeline.md` states this order. A caller composing operations of its own
    /// depends on it: truss applies its options in a fixed order whatever order they were
    /// given in, so a chain needing a different one has to be split across invocations.
    #[test]
    fn the_pipeline_rotates_before_it_crops() {
        // A 2x4 crop does not fit the 4x2 source, and does fit it once rotated.
        let result = transform_raster(TransformRequest::new(
            png_artifact(4, 2, Rgba([255, 0, 0, 255])),
            TransformOptions {
                format: Some(MediaType::Png),
                rotate: Rotation::from_degrees(90),
                crop: Some(CropRegion {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 4,
                }),
                ..TransformOptions::default()
            },
        ))
        .expect("the crop fits the rotated image");

        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(4));
    }

    /// The crop runs before the resize, so a single-axis resize scales the cropped region.
    #[test]
    fn the_pipeline_crops_before_it_resizes() {
        // 8x4 cropped to a 4x4 square, then widened to 8: crop-first is 8x8. A resize
        // running first would produce 8x4 and then crop to 4x4.
        let result = transform_raster(TransformRequest::new(
            png_artifact(8, 4, Rgba([255, 0, 0, 255])),
            TransformOptions {
                format: Some(MediaType::Png),
                crop: Some(CropRegion {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                }),
                width: Some(8),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.width, Some(8));
        assert_eq!(result.artifact.metadata.height, Some(8));
    }

    /// The watermark is composited after the resize, so it keeps its own size.
    #[test]
    fn the_pipeline_resizes_before_it_watermarks() {
        let watermark = sniff_artifact(RawArtifact::new(
            png_artifact(4, 4, Rgba([0, 0, 255, 255])).bytes,
            None,
        ))
        .expect("sniff watermark");

        let result = transform_raster(TransformRequest::with_watermark(
            png_artifact(8, 8, Rgba([255, 0, 0, 255])),
            TransformOptions {
                format: Some(MediaType::Png),
                width: Some(64),
                height: Some(64),
                fit: Some(Fit::Fill),
                ..TransformOptions::default()
            },
            WatermarkInput {
                image: watermark,
                position: Position::TopLeft,
                opacity: 100,
                margin: 0,
            },
        ))
        .expect("transform");

        let image = image::load_from_memory_with_format(&result.artifact.bytes, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();

        // A 4x4 watermark on a 64x64 output covers (0,0) and leaves (8,8) alone. Had it
        // been composited before the resize, the scale would have grown it to 32x32.
        assert_eq!(
            image.get_pixel(0, 0)[2],
            255,
            "the watermark is at the corner"
        );
        assert_eq!(
            image.get_pixel(8, 8)[2],
            0,
            "the watermark was not scaled with the image"
        );
    }

    // ── Output orientation reporting ────────────────────────────────────

    /// A transform that applies the orientation reports no pending one.
    #[test]
    fn transform_result_reports_no_orientation_once_it_has_been_applied() {
        let result = transform_raster(TransformRequest::new(
            jpeg_artifact_with_metadata(4, 2, Some(6), None),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.orientation, None);
        assert_eq!(result.artifact.metadata.width, Some(2));
        assert_eq!(result.artifact.metadata.height, Some(4));
    }

    /// With auto-orientation off and the metadata retained, the output still carries the
    /// tag, and the reported metadata says so rather than claiming there is none.
    #[test]
    fn transform_result_reports_the_orientation_the_output_still_carries() {
        let result = transform_raster(TransformRequest::new(
            jpeg_artifact_with_metadata(4, 2, Some(6), None),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                auto_orient: false,
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.orientation, Some(6));
        assert_eq!(
            result.artifact.metadata.oriented_dimensions(),
            Some(crate::core::Dimensions::new(2, 4)),
            "a caller reading the oriented size gets what a viewer will show"
        );
    }

    // ── fit=cover intermediate buffer limit ─────────────────────────────

    /// A cover request whose intermediate buffer is oversized is rejected, not attempted.
    ///
    /// The check runs on dimensions alone, so this test never allocates the buffer it is
    /// about: a 10000x1 source scaled to cover a 3x9999 box is 99,990,000x9999 pixels.
    #[test]
    fn cover_rejects_an_oversized_intermediate_buffer() {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(10000, 1));

        let error = check_output_pixel_limit(
            &image,
            Some(3),
            Some(9999),
            Some(Fit::Cover),
            false,
            MediaType::Png,
        )
        .expect_err("cover into an opposite aspect ratio should exceed the limit");

        assert!(
            matches!(error, TransformError::LimitExceeded(ref message) if message.contains("fit=cover")),
            "unexpected error: {error}"
        );
    }

    /// The same request succeeds under the fit modes that scale by the smaller ratio.
    #[test]
    fn the_other_fit_modes_accept_what_cover_rejects() {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(10000, 1));

        for fit in [Fit::Contain, Fit::Inside, Fit::Fill] {
            check_output_pixel_limit(
                &image,
                Some(3),
                Some(9999),
                Some(fit),
                false,
                MediaType::Png,
            )
            .unwrap_or_else(|error| panic!("{fit:?} should be within the limit: {error}"));
        }
    }

    /// An ordinary panorama cropped to a portrait box is rejected rather than silently
    /// allocating an intermediate buffer several times the output limit.
    #[test]
    fn cover_rejects_a_panorama_cropped_to_a_portrait_box() {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(4000, 100));

        let error = check_output_pixel_limit(
            &image,
            Some(200),
            Some(2000),
            Some(Fit::Cover),
            false,
            MediaType::Png,
        )
        .expect_err("80000x2000 is over the output limit");

        assert!(
            matches!(error, TransformError::LimitExceeded(_)),
            "unexpected error: {error}"
        );
    }

    /// A cover request that fits stays accepted.
    #[test]
    fn cover_accepts_an_intermediate_buffer_within_the_limit() {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(4000, 3000));

        check_output_pixel_limit(
            &image,
            Some(200),
            Some(2000),
            Some(Fit::Cover),
            false,
            MediaType::Png,
        )
        .expect("2667x2000 is within the limit");
    }

    /// `withoutEnlargement` caps the scale at 1.0, so it cannot produce a large buffer.
    #[test]
    fn cover_without_enlargement_never_scales_past_the_source() {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(10000, 1));

        check_output_pixel_limit(
            &image,
            Some(3),
            Some(9999),
            Some(Fit::Cover),
            true,
            MediaType::Png,
        )
        .expect("the scale is clamped to 1.0, so the buffer stays at the source size");
    }

    /// The whole pipeline reports the limit rather than aborting on the allocation.
    #[test]
    fn transform_raster_rejects_an_oversized_cover_intermediate() {
        let error = transform_raster(TransformRequest::new(
            png_artifact(1000, 1, Rgba([255, 0, 0, 255])),
            TransformOptions {
                format: Some(MediaType::Png),
                width: Some(3),
                height: Some(9999),
                fit: Some(Fit::Cover),
                ..TransformOptions::default()
            },
        ))
        .expect_err("cover should be rejected before the resize");

        assert!(
            matches!(error, TransformError::LimitExceeded(ref message) if message.contains("fit=cover")),
            "unexpected error: {error}"
        );
    }

    // ── Alpha flattening for formats without an alpha channel ───────────

    /// Decodes the single pixel at (0, 0) of an encoded image.
    fn first_pixel(bytes: &[u8], format: ImageFormat) -> Rgba<u8> {
        let image = image::load_from_memory_with_format(bytes, format).expect("decode output");
        *image.to_rgba8().get_pixel(0, 0)
    }

    /// Every channel is within `tolerance` of the expected value.
    fn assert_close(actual: Rgba<u8>, expected: [u8; 3], tolerance: i16, what: &str) {
        for channel in 0..3 {
            let difference = i16::from(actual[channel]) - i16::from(expected[channel]);
            assert!(
                difference.abs() <= tolerance,
                "{what}: channel {channel} was {}, expected about {}",
                actual[channel],
                expected[channel]
            );
        }
    }

    fn convert_to(artifact: Artifact, options: TransformOptions) -> Artifact {
        transform_raster(TransformRequest::new(artifact, options))
            .expect("transform")
            .artifact
    }

    /// Half-transparent red over the default background is a light red, not a saturated one.
    #[test]
    fn jpeg_output_composites_alpha_over_the_default_white_background() {
        let output = convert_to(
            png_artifact(8, 8, Rgba([255, 0, 0, 128])),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                ..TransformOptions::default()
            },
        );

        assert_close(
            first_pixel(&output.bytes, ImageFormat::Jpeg),
            [255, 127, 127],
            4,
            "50% red on white",
        );
    }

    /// An explicit background is honored without a padding stage in the request.
    #[test]
    fn jpeg_output_composites_alpha_over_an_explicit_background() {
        let output = convert_to(
            png_artifact(8, 8, Rgba([255, 0, 0, 128])),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                background: Some(Rgba8 {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                ..TransformOptions::default()
            },
        );

        assert_close(
            first_pixel(&output.bytes, ImageFormat::Jpeg),
            [127, 0, 0],
            4,
            "50% red on black",
        );
    }

    /// A fully transparent pixel is the background, not the black that sat under the alpha.
    #[test]
    fn jpeg_output_renders_fully_transparent_pixels_as_the_background() {
        let source = png_artifact(8, 8, Rgba([0, 0, 0, 0]));

        let default_background = convert_to(
            source.clone(),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                ..TransformOptions::default()
            },
        );
        assert_close(
            first_pixel(&default_background.bytes, ImageFormat::Jpeg),
            [255, 255, 255],
            4,
            "transparent with no background",
        );

        let explicit_background = convert_to(
            source,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                background: Some(Rgba8 {
                    r: 0,
                    g: 0,
                    b: 255,
                    a: 255,
                }),
                ..TransformOptions::default()
            },
        );
        assert_close(
            first_pixel(&explicit_background.bytes, ImageFormat::Jpeg),
            [0, 0, 255],
            4,
            "transparent with an explicit background",
        );
    }

    /// The direct path and the padding path resolve transparency the same way.
    ///
    /// This equivalence is the property that was broken: a request that happened to include
    /// a `contain` resize composited correctly while the same conversion without one did not.
    #[test]
    fn jpeg_output_agrees_with_and_without_a_padding_stage() {
        let background = Some(Rgba8 {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        });

        let direct = convert_to(
            png_artifact(8, 8, Rgba([0, 0, 255, 64])),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                background,
                ..TransformOptions::default()
            },
        );
        let padded = convert_to(
            png_artifact(8, 8, Rgba([0, 0, 255, 64])),
            TransformOptions {
                format: Some(MediaType::Jpeg),
                background,
                width: Some(16),
                height: Some(8),
                fit: Some(Fit::Contain),
                ..TransformOptions::default()
            },
        );

        let direct_pixel = first_pixel(&direct.bytes, ImageFormat::Jpeg);
        let padded_pixel = *image::load_from_memory_with_format(&padded.bytes, ImageFormat::Jpeg)
            .expect("decode padded")
            .to_rgba8()
            .get_pixel(8, 4);
        assert_close(
            direct_pixel,
            [padded_pixel[0], padded_pixel[1], padded_pixel[2]],
            6,
            "direct conversion versus padded conversion",
        );
    }

    /// Formats that carry alpha keep it. Flattening is only correct where it cannot survive.
    #[test]
    fn alpha_capable_output_formats_keep_their_transparency() {
        for format in [
            MediaType::Png,
            MediaType::Webp,
            MediaType::Bmp,
            MediaType::Tiff,
        ] {
            let output = convert_to(
                png_artifact(8, 8, Rgba([255, 0, 0, 128])),
                TransformOptions {
                    format: Some(format),
                    ..TransformOptions::default()
                },
            );
            assert_eq!(
                output.metadata.has_alpha,
                Some(true),
                "{} output should keep the alpha channel",
                format.as_name()
            );
        }
    }

    // ── Exhaustive EXIF orientation tests (issue #106) ──────────────────

    /// Every EXIF orientation, checked by where a single marker pixel lands.
    ///
    /// The expected coordinates are derived from the TIFF/EXIF definition of each value
    /// rather than from the implementation. Orientations 5 to 8 all turn a 4x2 image into
    /// a 2x4 one, so a dimension assertion cannot tell them apart; the marker can.
    #[test]
    fn apply_exif_orientation_places_the_marker_pixel_per_the_exif_definition() {
        // (orientation, expected dimensions, expected marker position, meaning)
        let cases = [
            (1, (4, 2), (0, 0), "no transform"),
            (2, (4, 2), (3, 0), "mirror horizontal"),
            (3, (4, 2), (3, 1), "rotate 180"),
            (4, (4, 2), (0, 1), "mirror vertical"),
            (5, (2, 4), (0, 0), "mirror horizontal and rotate 270 CW"),
            (6, (2, 4), (1, 0), "rotate 90 CW"),
            (7, (2, 4), (1, 3), "mirror horizontal and rotate 90 CW"),
            (8, (2, 4), (0, 3), "rotate 270 CW"),
        ];

        let marker = Rgba([255, 0, 0, 255]);
        for (orientation, dimensions, (marker_x, marker_y), meaning) in cases {
            let mut image = RgbaImage::from_pixel(4, 2, Rgba([0, 0, 0, 255]));
            image.put_pixel(0, 0, marker);
            let result = apply_exif_orientation(DynamicImage::ImageRgba8(image), orientation);
            let rgba = result.to_rgba8();
            assert_eq!(
                rgba.dimensions(),
                dimensions,
                "orientation {orientation} ({meaning}) produced the wrong dimensions"
            );
            assert_eq!(
                *rgba.get_pixel(marker_x, marker_y),
                marker,
                "orientation {orientation} ({meaning}) put the marker somewhere else"
            );
        }
    }

    /// Orientation 5 and 7 differ. They were each other's transform until this was pinned.
    #[test]
    fn apply_exif_orientation_5_and_7_differ() {
        let mut image = RgbaImage::from_pixel(4, 2, Rgba([0, 0, 0, 255]));
        image.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        let source = DynamicImage::ImageRgba8(image);

        let five = apply_exif_orientation(source.clone(), 5).to_rgba8();
        let seven = apply_exif_orientation(source, 7).to_rgba8();

        assert_ne!(five.into_raw(), seven.into_raw());
    }

    /// Orientation values outside 1..=8 leave the image alone.
    #[test]
    fn apply_exif_orientation_passes_through_out_of_range_values() {
        for orientation in [0, 9, u16::MAX] {
            let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 2, Rgba([1, 2, 3, 255])));
            let result = apply_exif_orientation(image, orientation);
            assert_eq!(
                result.dimensions(),
                (4, 2),
                "orientation {orientation} should be a no-op"
            );
        }
    }

    /// End-to-end test: JPEG with each EXIF orientation value is auto-corrected
    /// during transform. Orientations 5-8 swap dimensions.
    #[test]
    fn transform_raster_auto_orients_all_jpeg_orientations() {
        for orientation in 1..=8u16 {
            let artifact = jpeg_artifact_with_metadata(4, 2, Some(orientation), None);
            let result = transform_raster(TransformRequest::new(
                artifact,
                TransformOptions {
                    format: Some(MediaType::Jpeg),
                    ..TransformOptions::default()
                },
            ))
            .unwrap_or_else(|e| panic!("orientation {orientation} should succeed: {e}"));

            let (expected_w, expected_h) = if orientation >= 5 { (2, 4) } else { (4, 2) };
            assert_eq!(
                result.artifact.metadata.width,
                Some(expected_w),
                "orientation {orientation}: expected width {expected_w}"
            );
            assert_eq!(
                result.artifact.metadata.height,
                Some(expected_h),
                "orientation {orientation}: expected height {expected_h}"
            );
        }
    }

    /// PNG, WebP, and TIFF carry the same tag, and every browser honours it in all three.
    /// Reading it in one container and not the others turns the container a photo happens
    /// to arrive in into the thing that decides whether the picture comes out upright.
    #[rstest]
    #[case(MediaType::Png)]
    #[case(MediaType::Webp)]
    #[case(MediaType::Tiff)]
    fn transform_raster_auto_orients_every_container_that_carries_the_tag(
        #[case] media_type: MediaType,
    ) {
        let bytes = match media_type {
            MediaType::Png => png_artifact_with_metadata(4, 2, Some(6), None).bytes,
            MediaType::Webp => webp_artifact_with_metadata(4, 2, Some(6), None).bytes,
            MediaType::Tiff => tiff_bytes_with_orientation(4, 2, 6),
            other => unreachable!("{other:?}"),
        };
        let artifact = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff");

        assert_eq!(
            artifact.metadata.orientation,
            Some(6),
            "{media_type:?}: the sniffer should report the tag"
        );

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                ..TransformOptions::default()
            },
        ))
        .unwrap_or_else(|error| panic!("{media_type:?} should transform: {error}"));

        assert_eq!(
            (
                result.artifact.metadata.width,
                result.artifact.metadata.height
            ),
            (Some(2), Some(4)),
            "{media_type:?}: a quarter turn should have been applied"
        );
    }

    /// Whether the tag survives is a fact about the bytes, not about the policy: a TIFF's
    /// metadata is never read, and BMP and TIFF outputs carry none, so keeping the metadata
    /// keeps nothing in those cases and the drop has to be said.
    #[rstest]
    #[case::tiff_input_to_png(MediaType::Tiff, MediaType::Png)]
    #[case::jpeg_input_to_bmp(MediaType::Jpeg, MediaType::Bmp)]
    #[case::jpeg_input_to_tiff(MediaType::Jpeg, MediaType::Tiff)]
    fn transform_raster_warns_when_a_kept_orientation_never_reaches_the_output(
        #[case] input: MediaType,
        #[case] output: MediaType,
    ) {
        let bytes = match input {
            MediaType::Tiff => tiff_bytes_with_orientation(4, 2, 6),
            MediaType::Jpeg => jpeg_artifact_with_metadata(4, 2, Some(6), None).bytes,
            other => unreachable!("{other:?}"),
        };
        let artifact = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff");

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(output),
                auto_orient: false,
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .unwrap_or_else(|error| panic!("{input:?} to {output:?} should transform: {error}"));

        assert_eq!(
            result.artifact.metadata.orientation, None,
            "{input:?} to {output:?}: the tag should not have survived"
        );
        assert!(
            result.warnings.iter().any(|warning| matches!(
                warning,
                TransformWarning::OrientationDropped { orientation: 6 }
            )),
            "{input:?} to {output:?}: expected an OrientationDropped warning, got {:?}",
            result.warnings
        );
    }

    /// The negative: when the tag does reach the output there is nothing to warn about, and
    /// the output's metadata reports the tag `inspect` will find in it.
    #[test]
    fn transform_raster_does_not_warn_when_the_kept_orientation_reaches_the_output() {
        let artifact = jpeg_artifact_with_metadata(4, 2, Some(6), None);

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Jpeg),
                auto_orient: false,
                strip_metadata: false,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert_eq!(result.artifact.metadata.orientation, Some(6));
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    }

    /// The #331 warning is about the combination, not about the container.
    #[test]
    fn transform_raster_warns_when_a_png_orientation_is_dropped_unapplied() {
        let bytes = png_artifact_with_metadata(4, 2, Some(6), None).bytes;
        let artifact = sniff_artifact(RawArtifact::new(bytes, None)).expect("sniff png");

        let result = transform_raster(TransformRequest::new(
            artifact,
            TransformOptions {
                format: Some(MediaType::Png),
                auto_orient: false,
                ..TransformOptions::default()
            },
        ))
        .expect("transform");

        assert!(
            result.warnings.iter().any(|warning| matches!(
                warning,
                TransformWarning::OrientationDropped { orientation: 6 }
            )),
            "expected an OrientationDropped warning, got {:?}",
            result.warnings
        );
    }
}

/// Properties of the size arithmetic, checked over generated sizes rather than a table.
///
/// The table tests above pin the cases someone thought of. These state what every answer has
/// to satisfy, whatever the source and the box, because a resize that is one pixel off for one
/// aspect ratio in a thousand never shows up in a table. The arithmetic runs on dimensions
/// alone, so a case costs nothing and proptest can try hundreds of them; the nightly workflow
/// raises `PROPTEST_CASES` to run many more.
#[cfg(test)]
mod properties {
    use super::{resize_content_size, resolved_output_dimensions, rotated_bounding_box};
    use crate::core::Fit;
    use proptest::prelude::*;

    /// A side length. Up to 10,000 keeps the products exact in `f64` and still covers the
    /// extreme aspect ratios (10,000 x 1) where rounding goes wrong.
    fn side() -> impl Strategy<Value = u32> {
        1u32..=10_000
    }

    fn size() -> impl Strategy<Value = (u32, u32)> {
        (side(), side())
    }

    fn fit() -> impl Strategy<Value = Fit> {
        prop_oneof![
            Just(Fit::Contain),
            Just(Fit::Cover),
            Just(Fit::Fill),
            Just(Fit::Inside)
        ]
    }

    proptest! {
        /// `contain`, `cover` and `fill` promise the requested box exactly when enlarging is
        /// allowed; only `inside` returns something smaller.
        #[test]
        fn a_box_fit_returns_the_box(
            source in size(),
            target in size(),
            fit in prop_oneof![Just(Fit::Contain), Just(Fit::Cover), Just(Fit::Fill)],
        ) {
            let output = resolved_output_dimensions(source, Some(target.0), Some(target.1), Some(fit), false);
            prop_assert_eq!(output, target);
        }

        /// `inside` stays within the box and touches it on at least one axis, which is what
        /// separates it from a smaller arbitrary size.
        #[test]
        fn inside_fits_the_box_and_touches_it(source in size(), target in size()) {
            let (width, height) = resolved_output_dimensions(source, Some(target.0), Some(target.1), Some(Fit::Inside), false);
            prop_assert!(width <= target.0 && height <= target.1, "{width}x{height} leaves the {target:?} box");
            prop_assert!(width == target.0 || height == target.1, "{width}x{height} touches neither side of {target:?}");
        }

        /// `inside` keeps the aspect ratio: the scaled sides differ from an exact scale by no
        /// more than the half pixel each one is rounded by.
        #[test]
        fn inside_keeps_the_aspect_ratio(source in size(), target in size()) {
            let (width, height) = resolved_output_dimensions(source, Some(target.0), Some(target.1), Some(Fit::Inside), false);
            let scale = f64::min(f64::from(target.0) / f64::from(source.0), f64::from(target.1) / f64::from(source.1));
            for (got, side) in [(width, source.0), (height, source.1)] {
                let exact = (f64::from(side) * scale).max(1.0);
                prop_assert!((f64::from(got) - exact).abs() <= 0.5 + 1e-9, "side {side} scaled by {scale} is {exact}, got {got}");
            }
        }

        /// `cover` has to overflow the box to fill it, so the content it scales to is at least
        /// the box on both axes, and the output it crops back to is the box.
        #[test]
        fn cover_content_covers_the_box(source in size(), target in size()) {
            let content = resize_content_size(source, Some(target.0), Some(target.1), Some(Fit::Cover), false);
            prop_assert!(content.0 >= target.0 && content.1 >= target.1, "{content:?} does not cover {target:?}");
        }

        /// `contain` pads, so the content inside the box is never larger than the box.
        #[test]
        fn contain_content_fits_the_box(source in size(), target in size()) {
            let content = resize_content_size(source, Some(target.0), Some(target.1), Some(Fit::Contain), false);
            prop_assert!(content.0 <= target.0 && content.1 <= target.1, "{content:?} overflows {target:?}");
        }

        /// `--without-enlargement` never makes the content larger than the source on either
        /// axis, whatever the fit mode and box.
        #[test]
        fn without_enlargement_never_grows_the_content(source in size(), target in size(), fit in fit()) {
            let content = resize_content_size(source, Some(target.0), Some(target.1), Some(fit), true);
            prop_assert!(content.0 <= source.0 && content.1 <= source.1, "{content:?} grew past {source:?}");
        }

        /// `--without-enlargement` changes nothing when the request only shrinks.
        #[test]
        fn without_enlargement_is_inert_for_a_shrink(source in size(), fit in fit(), numerator in 1u32..=100) {
            let target = ((source.0 * numerator / 100).max(1), (source.1 * numerator / 100).max(1));
            let free = resolved_output_dimensions(source, Some(target.0), Some(target.1), Some(fit), false);
            let clamped = resolved_output_dimensions(source, Some(target.0), Some(target.1), Some(fit), true);
            prop_assert_eq!(free, clamped);
        }

        /// A single axis is a scale request: the named side is exactly what was asked for and
        /// the other follows the aspect ratio to the nearest pixel.
        #[test]
        fn one_axis_keeps_the_aspect_ratio(source in size(), width in side()) {
            let (got_width, got_height) = resolved_output_dimensions(source, Some(width), None, None, false);
            prop_assert_eq!(got_width, width);
            let exact = f64::from(source.1) * f64::from(width) / f64::from(source.0);
            prop_assert!((f64::from(got_height) - exact.max(1.0)).abs() <= 0.5 + 1e-9, "{source:?} at width {width} gives height {got_height}, exact {exact}");
        }

        /// Asking for the size the image already has, in any fit mode, is the identity.
        #[test]
        fn the_source_size_is_a_fixed_point(source in size(), fit in fit(), without_enlargement in any::<bool>()) {
            let output = resolved_output_dimensions(source, Some(source.0), Some(source.1), Some(fit), without_enlargement);
            prop_assert_eq!(output, source);
        }

        /// The rotated canvas holds the whole image: it is never smaller than either side
        /// projected onto it, and turning the other way needs the same canvas.
        #[test]
        fn a_rotated_canvas_holds_the_image(source in size(), degrees in 0u16..360) {
            let (width, height) = rotated_bounding_box(source.0, source.1, degrees);
            let opposite = rotated_bounding_box(source.0, source.1, (360 - degrees) % 360);
            prop_assert_eq!((width, height), opposite);
            let radians = f64::from(degrees).to_radians();
            let (sin, cos) = radians.sin_cos();
            let need_w = f64::from(source.0) * cos.abs() + f64::from(source.1) * sin.abs();
            let need_h = f64::from(source.0) * sin.abs() + f64::from(source.1) * cos.abs();
            prop_assert!(f64::from(width) + 1e-6 >= need_w && f64::from(height) + 1e-6 >= need_h);
            prop_assert!(f64::from(width) < need_w + 1.0 + 1e-6 && f64::from(height) < need_h + 1.0 + 1e-6, "{width}x{height} is larger than {need_w}x{need_h} needs");
        }

        /// A half turn and a quarter turn relate the canvas the obvious way: adding 90
        /// degrees swaps the sides, adding 180 keeps them.
        #[test]
        fn a_quarter_turn_swaps_the_canvas(source in size(), degrees in 0u16..360) {
            let base = rotated_bounding_box(source.0, source.1, degrees);
            let half = rotated_bounding_box(source.0, source.1, (degrees + 180) % 360);
            let quarter = rotated_bounding_box(source.0, source.1, (degrees + 90) % 360);
            prop_assert_eq!(base, half);
            prop_assert_eq!((base.1, base.0), quarter);
        }
    }
}
