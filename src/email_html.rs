use anyhow::{Context, Result, bail};
use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use blitz_dom::{DocumentConfig, Point, UserAgentStylesheet};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use gpui::{Image, ImageFormat};
use image::{ImageEncoder, codecs::png::PngEncoder};
use std::sync::{Arc, mpsc};
use tokio::sync::mpsc as async_mpsc;

const MAX_INLINE_IMAGE_BYTES: usize = 1024 * 1024;

/// The renderer can display sanitized, locally embedded raster images without
/// opening a network connection. Every remote or unsupported request resolves
/// as an empty resource, so it cannot stall document painting.
struct InlineOnlyNetProvider;

impl NetProvider for InlineOnlyNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let requested_url = request.url.to_string();
        let bytes = decode_inline_image(&requested_url).unwrap_or_default();
        handler.bytes(requested_url, Bytes::from(bytes));
    }
}

fn decode_inline_image(url: &str) -> Option<Vec<u8>> {
    let (metadata, encoded) = url.strip_prefix("data:")?.split_once(',')?;
    let (mime, encoding) = metadata.split_once(';')?;
    if !matches!(
        mime.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) || !encoding.eq_ignore_ascii_case("base64")
        || encoded.len() > MAX_INLINE_IMAGE_BYTES.saturating_mul(4) / 3 + 8
    {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    (bytes.len() <= MAX_INLINE_IMAGE_BYTES).then_some(bytes)
}

const LOGICAL_WIDTH: u32 = 720;
const SCALE_FACTOR: f32 = 2.0;
const TILE_HEIGHT: u32 = 512;
const MAX_RENDER_HEIGHT: u32 = 16_384;
const MAX_RENDERED_BYTES: usize = 12 * 1024 * 1024;

const EMAIL_USER_AGENT_CSS: &str = r#"
html, body {
  background-color: #fff;
  color: #111;
  font-family: Arial, "Liberation Sans", "Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", sans-serif;
  overflow-wrap: break-word;
  word-break: normal;
}
body { margin: 0; padding: 0; }
table { max-width: 100%; }
img { max-width: 100%; height: auto; }
pre, listing, xmp, plaintext { white-space: pre-wrap; }
a:any-link { color: #0969da; }
"#;

pub struct RenderedEmail {
    pub tiles: Vec<RenderedEmailTile>,
    pub truncated: bool,
    pub selection: HtmlSelection,
}

pub struct RenderedEmailTile {
    pub image: Arc<Image>,
    pub logical_height: f32,
}

#[derive(Clone)]
pub struct HtmlSelection {
    sender: mpsc::Sender<SelectionCommand>,
}

#[derive(Clone, Copy)]
pub struct HtmlSelectionPoint {
    pub x: f32,
    pub y: f32,
    pub scroll_y: f32,
}

enum SelectionCommand {
    Begin(HtmlSelectionPoint),
    Extend(HtmlSelectionPoint),
    Finish(HtmlSelectionPoint),
}

pub struct HtmlSelectionUpdate {
    pub text: Option<String>,
    pub tiles: Vec<(usize, Arc<Image>)>,
}

pub struct HtmlRenderTask {
    pub rendered: RenderedEmail,
    pub selection_updates: async_mpsc::UnboundedReceiver<HtmlSelectionUpdate>,
}

impl HtmlSelection {
    pub fn begin(&self, point: HtmlSelectionPoint) {
        let _ = self.sender.send(SelectionCommand::Begin(point));
    }

    pub fn extend(&self, point: HtmlSelectionPoint) {
        let _ = self.sender.send(SelectionCommand::Extend(point));
    }

    pub fn finish(&self, point: HtmlSelectionPoint) {
        let _ = self.sender.send(SelectionCommand::Finish(point));
    }
}

struct HtmlRenderer {
    document: HtmlDocument,
    renderer: VelloCpuImageRenderer,
    logical_height: f32,
    tile_count: usize,
    truncated: bool,
    rgba: Vec<u8>,
}

impl HtmlRenderer {
    fn new(html: &str) -> Result<Self> {
        let physical_width = LOGICAL_WIDTH * SCALE_FACTOR as u32;
        let physical_tile_height = TILE_HEIGHT * SCALE_FACTOR as u32;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(Viewport::new(
                    physical_width,
                    physical_tile_height,
                    SCALE_FACTOR,
                    ColorScheme::Light,
                )),
                ua_stylesheets: vec![
                    UserAgentStylesheet::default_sheet(),
                    UserAgentStylesheet::parse(EMAIL_USER_AGENT_CSS),
                ],
                // This provider only decodes bounded data URLs from sanitized inline
                // raster images. Remote images, fonts, and stylesheets never load.
                net_provider: Some(Arc::new(InlineOnlyNetProvider)),
                ..Default::default()
            },
        );
        document.resolve(0.0);

        let measured_height = document.root_element().final_layout().size.height;
        if !measured_height.is_finite() || measured_height < 0.0 {
            bail!("the HTML message has an invalid layout size");
        }
        let truncated = measured_height > MAX_RENDER_HEIGHT as f32;
        let logical_height = measured_height.ceil().clamp(1.0, MAX_RENDER_HEIGHT as f32);
        let tile_count = (logical_height as u32).div_ceil(TILE_HEIGHT);
        let renderer = VelloCpuImageRenderer::new(physical_width, physical_tile_height);
        Ok(Self {
            document,
            renderer,
            logical_height,
            tile_count: tile_count as usize,
            truncated,
            rgba: Vec::new(),
        })
    }

    fn render_all_tiles(&mut self) -> Result<Vec<RenderedEmailTile>> {
        let mut tiles = Vec::with_capacity(self.tile_count);
        let mut rendered_bytes = 0usize;
        for index in 0..self.tile_count {
            let tile = self.render_tile(index)?;
            rendered_bytes = rendered_bytes.saturating_add(tile.image.bytes().len());
            if rendered_bytes > MAX_RENDERED_BYTES {
                bail!("the HTML message exceeds the local rendering limit");
            }
            tiles.push(tile);
        }
        Ok(tiles)
    }

    fn render_tile(&mut self, index: usize) -> Result<RenderedEmailTile> {
        let physical_width = LOGICAL_WIDTH * SCALE_FACTOR as u32;
        let logical_y = (index as u32).saturating_mul(TILE_HEIGHT);
        let tile_logical_height = (self.logical_height - logical_y as f32).min(TILE_HEIGHT as f32);
        let tile_physical_height = (tile_logical_height * SCALE_FACTOR).ceil() as u32;
        let expected_size = physical_width as usize * tile_physical_height as usize * 4;
        self.rgba.resize(expected_size, 0);
        self.renderer.resize(physical_width, tile_physical_height);
        self.renderer.reset();
        self.document.set_viewport_scroll(Point {
            x: 0.0,
            y: logical_y as f64,
        });
        self.renderer.render(
            |painter| {
                paint_scene(
                    painter,
                    &mut self.document,
                    SCALE_FACTOR as f64,
                    physical_width,
                    tile_physical_height,
                    0,
                    0,
                );
            },
            &mut self.rgba,
        );
        self.document.set_viewport_scroll(Point::ZERO);

        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(
                &self.rgba,
                physical_width,
                tile_physical_height,
                image::ExtendedColorType::Rgba8,
            )
            .context("could not encode an HTML message tile")?;
        Ok(RenderedEmailTile {
            image: Arc::new(Image::from_bytes(ImageFormat::Png, png)),
            logical_height: tile_logical_height,
        })
    }

    fn update_selection(&mut self, point: HtmlSelectionPoint, begin: bool) {
        self.document.set_viewport_scroll(Point {
            x: 0.0,
            y: f64::from(point.scroll_y.clamp(0.0, self.logical_height)),
        });
        if begin {
            if let Some((node, offset)) = self.document.find_text_position(point.x, point.y) {
                self.document.set_text_selection(node, offset, node, offset);
            } else {
                self.document.clear_text_selection();
            }
        } else {
            let _ = self
                .document
                .extend_text_selection_to_point(point.x, point.y);
        }
        self.document.set_viewport_scroll(Point::ZERO);
    }

    fn run(
        mut self,
        commands: mpsc::Receiver<SelectionCommand>,
        updates: async_mpsc::UnboundedSender<HtmlSelectionUpdate>,
    ) {
        while let Ok(command) = commands.recv() {
            match command {
                SelectionCommand::Begin(point) => self.update_selection(point, true),
                SelectionCommand::Extend(point) => self.update_selection(point, false),
                SelectionCommand::Finish(point) => {
                    self.update_selection(point, false);
                    let text = self.document.get_selected_text();
                    let tiles = self
                        .render_all_tiles()
                        .map(|tiles| {
                            tiles
                                .into_iter()
                                .enumerate()
                                .map(|(index, tile)| (index, tile.image))
                                .collect()
                        })
                        .unwrap_or_default();
                    if updates.send(HtmlSelectionUpdate { text, tiles }).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

pub fn render_email_html(html: &str, ready: tokio::sync::oneshot::Sender<Result<HtmlRenderTask>>) {
    let result = (|| {
        let mut renderer = HtmlRenderer::new(html)?;
        let truncated = renderer.truncated;
        let tiles = renderer.render_all_tiles()?;
        let (selection_sender, selection_receiver) = mpsc::channel();
        let (updates_sender, updates_receiver) = async_mpsc::unbounded_channel();
        Ok::<_, anyhow::Error>((
            renderer,
            HtmlRenderTask {
                rendered: RenderedEmail {
                    tiles,
                    truncated,
                    selection: HtmlSelection {
                        sender: selection_sender,
                    },
                },
                selection_updates: updates_receiver,
            },
            selection_receiver,
            updates_sender,
        ))
    })();

    match result {
        Ok((renderer, task, commands, updates)) => {
            if ready.send(Ok(task)).is_ok() {
                renderer.run(commands, updates);
            }
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    }
}
