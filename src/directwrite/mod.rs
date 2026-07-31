//! Rasterization powered by DirectWrite.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::ptr::{self, NonNull};

use dwrote::{
    FontCollection, FontFace, FontFallback, FontStretch, FontStyle, FontWeight, GlyphOffset,
    GlyphRunAnalysis, TextAnalysisSource, TextAnalysisSourceMethods, DWRITE_GLYPH_RUN,
    DWRITE_RENDERING_MODE,
};

use winapi::shared::minwindef::FALSE;
use winapi::shared::ntdef::{HRESULT, LOCALE_NAME_MAX_LENGTH};
use winapi::shared::windef::RECT;
use winapi::shared::winerror::S_OK;
use winapi::um::dwrite;
use winapi::um::dwrite::{DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED};
use winapi::um::dwrite_2::{
    IDWriteColorGlyphRunEnumerator, IDWriteFactory2, DWRITE_COLOR_GLYPH_RUN,
};
use winapi::um::unknwnbase::IUnknown;
use winapi::um::winnls::GetUserDefaultLocaleName;
use winapi::Interface;

use super::{
    BitmapBuffer, Error, FontDesc, FontKey, GlyphKey, Metrics, RasterizedGlyph, Size, Slant, Style,
    Weight,
};

/// DirectWrite uses 0 for missing glyph symbols.
/// https://docs.microsoft.com/en-us/typography/opentype/spec/recom#glyph-0-the-notdef-glyph
const MISSING_GLYPH_INDEX: u16 = 0;

/// Palette index marking a COLR layer that must be painted in the current text colour.
/// https://learn.microsoft.com/en-us/windows/win32/api/dwrite_2/ns-dwrite_2-dwrite_color_glyph_run
const PALETTE_INDEX_TEXT_COLOR: u16 = 0xFFFF;

/// Cached DirectWrite font.
struct Font {
    face: FontFace,
    family_name: String,
    weight: FontWeight,
    style: FontStyle,
    stretch: FontStretch,
}

/// Owning handle to a COM interface, released on drop.
struct ComPtr<T>(NonNull<T>);

impl<T> ComPtr<T> {
    /// # Safety
    ///
    /// `ptr` must be a valid pointer to a COM interface, whose single reference is
    /// transferred to the returned handle.
    unsafe fn from_raw(ptr: *mut T) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    fn as_ptr(&self) -> *mut T {
        self.0.as_ptr()
    }
}

impl<T> Drop for ComPtr<T> {
    fn drop(&mut self) {
        // Every COM interface starts with the `IUnknown` vtable.
        unsafe { (*self.0.as_ptr().cast::<IUnknown>()).Release() };
    }
}

/// A single COLR layer: its coverage mask and the palette colour that fills it.
struct ColorLayer {
    bounds: RECT,
    /// ClearType coverage, 3 bytes per pixel.
    coverage: Vec<u8>,
    /// Straight, non-premultiplied RGBA in the `0..=1` range.
    color: [f32; 4],
}

pub struct DirectWriteRasterizer {
    fonts: HashMap<FontKey, Font>,
    keys: HashMap<FontDesc, FontKey>,
    available_fonts: FontCollection,
    fallback_sequence: Option<FontFallback>,

    /// Factory used to expand COLR glyphs into their colour layers.
    ///
    /// `None` before Windows 8.1, which predates `IDWriteFactory2`; colour glyphs then
    /// degrade to the monochrome path.
    color_factory: Option<ComPtr<IDWriteFactory2>>,
}

impl DirectWriteRasterizer {
    fn rasterize_glyph(
        &self,
        face: &FontFace,
        size: Size,
        character: char,
        glyph_index: u16,
    ) -> Result<RasterizedGlyph, Error> {
        let em_size = size.as_px();

        let glyph_run = DWRITE_GLYPH_RUN {
            fontFace: unsafe { face.as_ptr() },
            fontEmSize: em_size,
            glyphCount: 1,
            glyphIndices: &glyph_index,
            glyphAdvances: &0.0,
            glyphOffsets: &GlyphOffset::default(),
            isSideways: 0,
            bidiLevel: 0,
        };

        let rendering_mode = face.get_recommended_rendering_mode_default_params(
            em_size,
            1.,
            dwrote::DWRITE_MEASURING_MODE_NATURAL,
        );

        // Colour glyphs decompose into COLR layers which must be blended by hand. Only
        // fall through to the alpha mask below when the glyph has no colour form.
        if let Some(layers) = self.color_layers(&glyph_run, rendering_mode) {
            return Ok(composite_color_layers(&layers, character));
        }

        let glyph_analysis = GlyphRunAnalysis::create(
            &glyph_run,
            1.,
            None,
            rendering_mode,
            dwrote::DWRITE_MEASURING_MODE_NATURAL,
            0.0,
            0.0,
        )?;

        let bounds =
            glyph_analysis.get_alpha_texture_bounds(dwrote::DWRITE_TEXTURE_CLEARTYPE_3x1)?;

        let buffer = BitmapBuffer::Rgb(
            glyph_analysis.create_alpha_texture(dwrote::DWRITE_TEXTURE_CLEARTYPE_3x1, bounds)?,
        );

        Ok(RasterizedGlyph {
            character,
            width: bounds.right - bounds.left,
            height: bounds.bottom - bounds.top,
            top: -bounds.top,
            left: bounds.left,
            advance: (0, 0),
            buffer,
        })
    }

    /// Expand a glyph run into its COLR layers, rasterizing each one's coverage mask.
    ///
    /// Returns `None` when the glyph has no colour representation. That is the common
    /// case for ordinary text, so it is a plain signal rather than an error.
    fn color_layers(
        &self,
        glyph_run: &DWRITE_GLYPH_RUN,
        rendering_mode: DWRITE_RENDERING_MODE,
    ) -> Option<Vec<ColorLayer>> {
        let factory = self.color_factory.as_ref()?;

        let mut enumerator = ptr::null_mut();
        let hr = unsafe {
            (*factory.as_ptr()).TranslateColorGlyphRun(
                0.,
                0.,
                glyph_run,
                ptr::null(),
                dwrote::DWRITE_MEASURING_MODE_NATURAL,
                ptr::null(),
                0,
                &mut enumerator,
            )
        };

        // Monochrome glyphs report `DWRITE_E_NOCOLOR` here.
        if hr != S_OK {
            return None;
        }
        let enumerator: ComPtr<IDWriteColorGlyphRunEnumerator> =
            unsafe { ComPtr::from_raw(enumerator)? };

        let mut layers = Vec::new();
        loop {
            let mut has_run = FALSE;
            if unsafe { (*enumerator.as_ptr()).MoveNext(&mut has_run) } != S_OK || has_run == FALSE
            {
                break;
            }

            let mut color_run: *const DWRITE_COLOR_GLYPH_RUN = ptr::null();
            if unsafe { (*enumerator.as_ptr()).GetCurrentRun(&mut color_run) } != S_OK
                || color_run.is_null()
            {
                break;
            }

            // SAFETY: the run belongs to the enumerator and stays valid until `MoveNext`.
            let color_run = unsafe { &*color_run };

            // Each layer carries its own baseline offset relative to the origin passed to
            // `TranslateColorGlyphRun`, so all layer bounds share one coordinate space.
            let analysis = GlyphRunAnalysis::create(
                &color_run.glyphRun,
                1.,
                None,
                rendering_mode,
                dwrote::DWRITE_MEASURING_MODE_NATURAL,
                color_run.baselineOriginX,
                color_run.baselineOriginY,
            )
            .ok()?;

            let bounds =
                analysis.get_alpha_texture_bounds(dwrote::DWRITE_TEXTURE_CLEARTYPE_3x1).ok()?;

            // Blank layers carry no texture and would corrupt the union bounds.
            if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
                continue;
            }

            let coverage =
                analysis.create_alpha_texture(dwrote::DWRITE_TEXTURE_CLEARTYPE_3x1, bounds).ok()?;

            // The text colour a layer asks for is not known while rasterizing, and the
            // atlas never tints colour glyphs; white keeps such layers visible.
            let color = if color_run.paletteIndex == PALETTE_INDEX_TEXT_COLOR {
                [1., 1., 1., 1.]
            } else {
                let color = color_run.runColor;
                [color.r, color.g, color.b, color.a]
            };

            layers.push(ColorLayer { bounds, coverage, color });
        }

        (!layers.is_empty()).then_some(layers)
    }

    fn get_loaded_font(&self, font_key: FontKey) -> Result<&Font, Error> {
        self.fonts.get(&font_key).ok_or(Error::UnknownFontKey)
    }

    fn get_glyph_index(&self, face: &FontFace, character: char) -> u16 {
        face.get_glyph_indices(&[character as u32]).first().copied().unwrap_or(MISSING_GLYPH_INDEX)
    }

    fn get_fallback_font(&self, loaded_font: &Font, character: char) -> Option<dwrote::Font> {
        let fallback = self.fallback_sequence.as_ref()?;

        let mut buffer = [0u16; 2];
        character.encode_utf16(&mut buffer);

        let length = character.len_utf16() as u32;
        let utf16_codepoints = &buffer[..length as usize];

        let locale = get_current_locale();

        let text_analysis_source_data = TextAnalysisSourceData { locale: &locale, length };
        let text_analysis_source = TextAnalysisSource::from_text(
            Box::new(text_analysis_source_data),
            Cow::Borrowed(utf16_codepoints),
        );

        let fallback_result = fallback.map_characters(
            &text_analysis_source,
            0,
            length,
            &self.available_fonts,
            Some(&loaded_font.family_name),
            loaded_font.weight,
            loaded_font.style,
            loaded_font.stretch,
        );

        fallback_result.mapped_font
    }
}

/// Acquire the shared factory used to expand COLR glyphs.
///
/// Returns `None` when `IDWriteFactory2` is unavailable, which is the case before
/// Windows 8.1.
fn create_color_factory() -> Option<ComPtr<IDWriteFactory2>> {
    let mut factory: *mut IUnknown = ptr::null_mut();
    let hr = unsafe {
        DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED, &IDWriteFactory2::uuidof(), &mut factory)
    };

    if hr != S_OK {
        return None;
    }

    unsafe { ComPtr::from_raw(factory.cast::<IDWriteFactory2>()) }
}

/// Blend COLR layers back to front into a single premultiplied RGBA bitmap spanning
/// the union of their bounds.
fn composite_color_layers(layers: &[ColorLayer], character: char) -> RasterizedGlyph {
    let bounds = layers[1..].iter().fold(layers[0].bounds, |bounds, layer| RECT {
        left: bounds.left.min(layer.bounds.left),
        top: bounds.top.min(layer.bounds.top),
        right: bounds.right.max(layer.bounds.right),
        bottom: bounds.bottom.max(layer.bounds.bottom),
    });

    let width = (bounds.right - bounds.left) as usize;
    let height = (bounds.bottom - bounds.top) as usize;

    // Blend in floating point: a dozen rounds of 8-bit `src-over` drift visibly.
    let mut pixels = vec![0f32; width * height * 4];

    for layer in layers {
        let layer_width = (layer.bounds.right - layer.bounds.left) as usize;
        let offset_x = (layer.bounds.left - bounds.left) as usize;
        let offset_y = (layer.bounds.top - bounds.top) as usize;

        for (index, texel) in layer.coverage.chunks_exact(3).enumerate() {
            // ClearType measures coverage per subpixel; the atlas wants one alpha.
            let coverage = f32::from(texel[0]) + f32::from(texel[1]) + f32::from(texel[2]);
            let alpha = coverage / (3. * 255.) * layer.color[3];
            if alpha == 0. {
                continue;
            }

            let x = offset_x + index % layer_width;
            let y = offset_y + index / layer_width;
            let pixel = &mut pixels[(y * width + x) * 4..][..4];

            // `src-over`, with the source premultiplied as it is written.
            for (channel, color) in pixel[..3].iter_mut().zip(layer.color) {
                *channel = color.mul_add(alpha, *channel * (1. - alpha));
            }
            pixel[3] = alpha + pixel[3] * (1. - alpha);
        }
    }

    RasterizedGlyph {
        character,
        width: width as i32,
        height: height as i32,
        top: -bounds.top,
        left: bounds.left,
        advance: (0, 0),
        // Casts from float saturate, clamping any accumulated overshoot.
        buffer: BitmapBuffer::Rgba(pixels.iter().map(|value| (value * 255.) as u8).collect()),
    }
}

impl crate::Rasterize for DirectWriteRasterizer {
    fn new() -> Result<DirectWriteRasterizer, Error> {
        Ok(DirectWriteRasterizer {
            fonts: HashMap::new(),
            keys: HashMap::new(),
            available_fonts: FontCollection::system(),
            fallback_sequence: FontFallback::get_system_fallback(),
            color_factory: create_color_factory(),
        })
    }

    fn metrics(&self, key: FontKey, size: Size) -> Result<Metrics, Error> {
        let face = &self.get_loaded_font(key)?.face;
        let vmetrics = face.metrics().metrics0();

        let scale = size.as_px() / f32::from(vmetrics.designUnitsPerEm);

        let underline_position = f32::from(vmetrics.underlinePosition) * scale;
        let underline_thickness = f32::from(vmetrics.underlineThickness) * scale;

        let strikeout_position = f32::from(vmetrics.strikethroughPosition) * scale;
        let strikeout_thickness = f32::from(vmetrics.strikethroughThickness) * scale;

        let ascent = f32::from(vmetrics.ascent) * scale;
        let descent = -f32::from(vmetrics.descent) * scale;
        let line_gap = f32::from(vmetrics.lineGap) * scale;

        let line_height = f64::from(ascent - descent + line_gap);

        // Since all monospace characters have the same width, we use `!` for horizontal metrics.
        let character = '!';
        let glyph_index = self.get_glyph_index(face, character);

        let glyph_metrics = face.get_design_glyph_metrics(&[glyph_index], false);
        let hmetrics = glyph_metrics.first().ok_or(Error::MetricsNotFound)?;

        let average_advance = f64::from(hmetrics.advanceWidth) * f64::from(scale);

        Ok(Metrics {
            descent,
            average_advance,
            line_height,
            underline_position,
            underline_thickness,
            strikeout_position,
            strikeout_thickness,
        })
    }

    fn load_font(&mut self, desc: &FontDesc, _size: Size) -> Result<FontKey, Error> {
        // Fast path if face is already loaded.
        if let Some(key) = self.keys.get(desc) {
            return Ok(*key);
        }

        let family = self
            .available_fonts
            .get_font_family_by_name(&desc.name)
            .ok_or_else(|| Error::FontNotFound(desc.clone()))?;

        let font = match desc.style {
            Style::Description { weight, slant } => {
                // This searches for the "best" font - should mean we don't have to worry about
                // fallbacks if our exact desired weight/style isn't available.
                Ok(family.get_first_matching_font(weight.into(), FontStretch::Normal, slant.into()))
            },
            Style::Specific(ref style) => {
                let mut idx = 0;
                let count = family.get_font_count();

                loop {
                    if idx == count {
                        break Err(Error::FontNotFound(desc.clone()));
                    }

                    let font = family.get_font(idx);

                    if font.face_name() == *style {
                        break Ok(font);
                    }

                    idx += 1;
                }
            },
        }?;

        let key = FontKey::next();
        self.keys.insert(desc.clone(), key);
        self.fonts.insert(key, font.into());

        Ok(key)
    }

    fn get_glyph(&mut self, glyph: GlyphKey) -> Result<RasterizedGlyph, Error> {
        let loaded_font = self.get_loaded_font(glyph.font_key)?;

        let loaded_fallback_font;
        let mut font = loaded_font;
        let mut glyph_index = self.get_glyph_index(&loaded_font.face, glyph.character);
        if glyph_index == MISSING_GLYPH_INDEX {
            if let Some(fallback_font) = self.get_fallback_font(loaded_font, glyph.character) {
                loaded_fallback_font = Font::from(fallback_font);
                glyph_index = self.get_glyph_index(&loaded_fallback_font.face, glyph.character);
                font = &loaded_fallback_font;
            }
        }

        let rasterized_glyph =
            self.rasterize_glyph(&font.face, glyph.size, glyph.character, glyph_index)?;

        if glyph_index == MISSING_GLYPH_INDEX {
            Err(Error::MissingGlyph(rasterized_glyph))
        } else {
            Ok(rasterized_glyph)
        }
    }

    fn kerning(&mut self, _left: GlyphKey, _right: GlyphKey) -> (f32, f32) {
        (0., 0.)
    }
}

impl From<dwrote::Font> for Font {
    fn from(font: dwrote::Font) -> Font {
        Font {
            face: font.create_font_face(),
            family_name: font.family_name(),
            weight: font.weight(),
            style: font.style(),
            stretch: font.stretch(),
        }
    }
}

impl From<Weight> for FontWeight {
    fn from(weight: Weight) -> FontWeight {
        match weight {
            Weight::Bold => FontWeight::Bold,
            Weight::Normal => FontWeight::Regular,
        }
    }
}

impl From<Slant> for FontStyle {
    fn from(slant: Slant) -> FontStyle {
        match slant {
            Slant::Oblique => FontStyle::Oblique,
            Slant::Italic => FontStyle::Italic,
            Slant::Normal => FontStyle::Normal,
        }
    }
}

fn get_current_locale() -> String {
    let mut buffer = vec![0u16; LOCALE_NAME_MAX_LENGTH];
    let len =
        unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) as usize };

    // `len` includes null byte, which we don't need in Rust.
    OsString::from_wide(&buffer[..len - 1]).into_string().expect("Locale not valid unicode")
}

/// Font fallback information for dwrote's TextAnalysisSource.
struct TextAnalysisSourceData<'a> {
    locale: &'a str,
    length: u32,
}

impl TextAnalysisSourceMethods for TextAnalysisSourceData<'_> {
    fn get_locale_name(&self, _text_position: u32) -> (Cow<str>, u32) {
        (Cow::Borrowed(self.locale), self.length)
    }

    fn get_paragraph_reading_direction(&self) -> dwrite::DWRITE_READING_DIRECTION {
        dwrite::DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }
}

impl From<HRESULT> for Error {
    fn from(hresult: HRESULT) -> Self {
        let message = format!("a DirectWrite rendering error occurred: {:X}", hresult);
        Error::PlatformError(message)
    }
}
