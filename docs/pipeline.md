# Transform Pipeline

This document describes the image transformation pipeline that `transform()` applies to a raster input.

## Pipeline stages

```text
decode → auto-orient → rotate → crop → resize → blur → sharpen → grayscale → watermark → encode
```

| # | Stage | Guard | Description |
|---|-------|-------|-------------|
| 1 | **Decode** | — | Parse input bytes into a `DynamicImage` using the detected codec (JPEG, PNG, WebP, BMP, TIFF, GIF). An AVIF input never reaches this stage: it is refused as an unsupported input when it is sniffed. |
| 2 | **Auto-orient** | `auto_orient == true` | Apply the EXIF orientation tag, tags 2–8. Read from a JPEG APP1 segment, a PNG `eXIf` chunk, a WebP `EXIF` chunk, or a TIFF IFD entry; BMP and GIF cannot carry one. When the metadata is retained, the tag is reset so the viewer does not turn the pixels again. With auto-orient off, a tag the output does not record — because the input's metadata is not read, or the output format cannot carry it, or it was stripped — is reported as a warning. |
| 3 | **Rotate** | `rotate != 0` | Clockwise rotation by any whole number of degrees that fits in a signed 64-bit integer; one past it is refused as out of range. A multiple of 90 permutes pixels exactly; any other angle resamples bilinearly, grows the canvas to the rotated bounding box, and fills the exposed corners with `background`. |
| 4 | **Crop** | `crop` set | Extract a sub-region defined by `(x, y, width, height)`. |
| 5 | **Resize** | `width` and/or `height` set | Scale the image according to `fit` and `position`, honouring `without_enlargement`. See [Resize](#resize). |
| 6 | **Blur** | `blur` set | Gaussian blur with the given sigma (0.1–100.0). |
| 7 | **Sharpen** | `sharpen` set | Unsharp mask with the given sigma (0.1–100.0). |
| 8 | **Grayscale** | `grayscale == true` | Collapse the color channels to luminance (Rec. 601 weights), preserving alpha. Runs before the watermark so an overlay keeps its own colors, and after the stages that fill with `background`, so rotation corners and `fit=contain` padding are desaturated along with the image. |
| 9 | **Watermark** | `watermark` provided | Alpha-composite a watermark image at the specified position, opacity, and margin. |
| 10 | **Encode** | — | Encode to the output format (JPEG, PNG, WebP, BMP, TIFF) with optional quality and metadata injection. GIF and AVIF are not output formats. |

Each stage checks the optional deadline (server: 30 s) and returns `TransformError::LimitExceeded` if exceeded. The check happens between stages, so a stage already running is not interrupted and a transform can return after the deadline rather than at it. Encoding is where that shows, since no encoder truss calls can be stopped part way.

## The order is fixed

The stages run in the order above no matter what order the options were written in.
`--width 800 --rotate 90` and `--rotate 90 --width 800` are the same request: the rotation
happens first in both, and the resize sees the rotated image. The same holds for the HTTP
API, the WASM options object, and the signed-URL parameters.

A caller that has an ordered operation chain of its own — an image-style pipeline, a
method chain it is translating — therefore has to split it across invocations wherever its
order differs from this one, carrying the intermediate through a lossless format:

```sh
# "scale to 800 wide, then rotate 90" is two passes, because resize comes after rotate here
truss convert in.jpg -o pass1.png --width 800
truss convert pass1.png -o out.jpg --rotate 90
```

A chain that already follows this order needs one invocation, whatever order it is written
in. There is no option to change the order; see
[issue #328](https://github.com/nao1215/truss/issues/328) for the discussion of one.

"Resize, then crop" is one invocation when the resize is to the size `cover` would pick,
the smallest size at which the image covers the box, and the crop is anchored:
`--fit cover --position` keeps the window at that anchor and gives the same pixels as that
resize followed by a crop at the left, center or right (top, center or bottom) offset. A
`--background` with any opacity breaks the equivalence for a source with transparency,
because `cover` composites over it and a plain crop does not. A resize to any other size,
or a crop at any other offset, is two passes, or one pass with the rectangle converted to
source coordinates and `--crop` before the resize, which samples the same region but rounds
its edges to whole source pixels.

## Deadline checkpoints

The server adapter injects a 30-second deadline. The pipeline checks elapsed time after decode, rotate, crop, resize, blur, sharpen, grayscale, watermark, and encode. The CLI does not set a deadline.

## Resize

`fit` decides how the image is arranged relative to the requested box. All four modes scale
with the same Lanczos3 filter; they differ in what the output size ends up being.

The filter runs in premultiplied alpha, so the color stored in a fully transparent pixel does
not reach the visible pixels next to it. Blur and sharpen do the same.

| Mode | Scale factor | Output size |
|---|---|---|
| `contain` | `min(tw/w, th/h)` | exactly the box, padded with `background` |
| `inside` | `min(tw/w, th/h)` | the scaled content, no padding |
| `cover` | `max(tw/w, th/h)` | exactly the box, cropped at `position` (see `without_enlargement` below) |
| `fill` | per axis | exactly the box |

`contain` and `inside` compute the same scale. The only difference is that `contain` pads the
result out to the box and `inside` returns it, which is why a 640x427 source bounded by
200x200 is 200x200 under `contain` and 200x133 under `inside`.

`without_enlargement` is deliberately not part of any fit mode. It clamps the scale factor at
`1.0` (and, for `fill`, clamps each target axis to the source), which is meaningful for every
mode and for a single-axis resize. `contain` still reports the full box, because padding out
to the requested size is what `contain` means; only the content inside stops growing.

`cover` is the other mode whose output size the flag changes, and it is the one worth stating
because the table above says `cover` returns exactly the box. A crop cannot return more canvas
than there is content, so with the scale clamped the output is the box intersected with the
source: a 100x50 source asked for 200x200 comes back 100x50, and asked for 200x40 it comes back
100x40, which is a ratio the source never had. A caller who needs `cover` to keep its fixed
size, which is what a grid of thumbnails needs, should leave `without_enlargement` off and let
a small source scale up, or use `contain`, which pads to the box under either setting.

`resolved_output_dimensions` is the single place these rules live. Both the resize itself and
the `MAX_OUTPUT_PIXELS` check read from it, so the limit is always applied to the size that
actually gets allocated.

## Output size limits

Two limits apply to the size a transform produces, and both are checked from the dimensions
alone, before the buffer is allocated.

`MAX_OUTPUT_PIXELS` is 67,108,864 and bounds the area. It says nothing about the shape, so an
output can be tens of thousands of pixels on one axis as long as the other is small.

The output format's own ceiling bounds each axis. Two of the raster output formats set one,
and it comes from the format, or from the encoder truss reaches, rather than from truss:

| Output | Longest axis |
|---|---|
| `jpeg` | 65535 |
| `webp` | 16383 |
| `png`, `bmp`, `tiff` | no limit below `MAX_OUTPUT_PIXELS` |

An `svg` output is the sanitized document rather than a raster of a chosen size, so no ceiling
applies to it.

A request past either is `limit-exceeded`, exit 4 on the CLI and 413 over HTTP, refused before
the resize rather than by the encoder. The WebP number is the one the format states; truss's own
lossless path could write 16384 and no longer does.

## Rotation

`rotate` is normalized into `0..360` before it reaches the pipeline, so a negative angle
turns counter-clockwise and an angle past a full turn wraps. Degrees are whole numbers: the
value goes verbatim into the cache key and the signed-URL canonical string, and a fractional
angle would have to survive Rust and JavaScript float formatting identically for a signature
to verify.

A multiple of 90 takes an exact path that only permutes pixels. Any other angle:

- maps each destination pixel back through the inverse rotation and samples the source
  bilinearly, in premultiplied alpha so a transparent neighbor does not bleed its color into
  the rotated edge;
- expands the canvas to the axis-aligned bounding box of the rotated image, so the corners
  are never cropped away;
- fills the exposed area with `background`, defaulting to transparent, or white for output
  formats that carry no alpha channel — the same rule `fit=contain` padding already uses;
- is checked against `MAX_OUTPUT_PIXELS` before the canvas is allocated, because the input
  budget is larger than the output one and a 45-degree turn nearly doubles the pixel count.

## GIF input

GIF decodes through this pipeline like any other raster format, with two constraints that
sit ahead of it in `codecs::transform`:

- `format: gif` is rejected with `UnsupportedOutputMediaType`. truss has no GIF encoder;
  palette quantization and frame disposal are a different problem from the single-frame
  pipeline.
- An input whose `frame_count` is greater than 1 is rejected with
  `UnsupportedInputMediaType`, naming the frame count. Reducing an animation to its first
  frame and reporting success would discard data with no signal to the caller. `sniff_artifact`
  still reports `frame_count` for animated GIFs, so `inspect` works on the same file.

Because "keep the input format" cannot resolve to GIF, `TransformOptions::normalize` resolves
an absent `format` to PNG for GIF input: lossless, and able to reproduce a palette and a
transparent color index exactly.

## SVG path

An SVG input takes the SVG path inside `transform()`, not this pipeline.

With a raster output the drawing is rasterized and then joins the raster pipeline. The size it is rasterized at is the size `fit` scales the content to, not the requested box, so the vector scale is uniform on both axes; the padding `contain` adds and the crop `cover` takes are applied afterwards by the same helpers the raster path uses, with the same `position` anchor and `background`. `withoutEnlargement` clamps that scale the same way it does for a raster source. The document's own size — its `width` and `height`, or its `viewBox` extent — is what all of this scales from, and it is what `truss inspect` reports. Both the rasterization buffer and the final canvas are checked against `MAX_OUTPUT_PIXELS` from dimensions alone, before either is allocated, because `cover` scales the content past the box it returns.

`rotate` runs before the resize here too, so the size the fit mode is asked about is the size of the rotated drawing and the output is the box that was requested, whatever the angle. The drawing is rasterized at the size that maps onto the rotated content size, which is exact for a quarter turn and, for any other angle, a uniform scale chosen so the rasterization is never coarser than the output needs.

`grayscale` is accepted for SVG input when the output is a raster format: it is applied to the rasterized pixels, after rotation, in the same position it occupies in the raster pipeline. So are `crop`, `blur`, `sharpen`, and `watermark`, for the same reason and each in its own position: the crop after the rotation and before the resize, blur and sharpen after the resize, the watermark last. A crop rectangle is measured against that same document size, and the region is rendered at the scale it needs rather than cut out of a rendering of the whole drawing, so a cropped request keeps the resolution a vector source is kept for without allocating a buffer the size of the source. A rotation is the exception: the rectangle is then in the rotated drawing's coordinates, the turn has to happen before the cut, and the whole drawing is rendered at the region's scale.

With `svg` output there is no pipeline at all: the document is sanitized and returned as its author wrote it. An option that asks for a different picture cannot be honoured there, so `width`, `height`, `rotate`, `grayscale`, `background`, `crop`, `blur`, `sharpen`, and `watermark` are rejected with `InvalidOptions` rather than ignored, in the same place `optimize` and `preserveExif` already are. `fit`, `position`, and `withoutEnlargement` require a width or a height, so they are refused through those. Rasterize to a raster format to transform the picture.
