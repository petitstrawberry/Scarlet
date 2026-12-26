//! The instance's screen inside its window, drawn by the outer Scarlet's GPU.
use super::{
    Host,
    backend::{Commands, Fence, IR, Image, define_texture, whole},
    transport::Rect,
};
use scarlet::device::graphics::output::DisplayRegion;
use sgfx::ir::{
    self, AddressMode, BlendComponent, BlendFactor, BlendOp, BlendState, BufferUsage, Color,
    CommandEncoder, FilterMode, FragmentProgram, LoadOp, PixelRect, ResourceTable, StoreOp,
    TextureId, TextureSampleMode, TextureUsage, VertexFormat,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

/// Images of the window that the window server and the GPU take turns with.
pub(crate) const TARGETS: usize = 3;
const VERTICES_PER_QUAD: usize = 6;
/// Position and texture coordinates, two floats each.
const FLOATS_PER_VERTEX: usize = 4;
const QUAD_BYTES: usize = VERTICES_PER_QUAD * FLOATS_PER_VERTEX * 4;

/// The smallest region that holds both.
pub(crate) fn union(a: Option<DisplayRegion>, b: DisplayRegion) -> DisplayRegion {
    let Some(a) = a else { return b };
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    DisplayRegion::new(
        x,
        y,
        (a.x + a.width).max(b.x + b.width) - x,
        (a.y + a.height).max(b.y + b.height) - y,
    )
}

fn intersection(a: DisplayRegion, b: DisplayRegion) -> Option<DisplayRegion> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let width = (a.x + a.width).min(b.x + b.width).checked_sub(x)?;
    let height = (a.y + a.height).min(b.y + b.height).checked_sub(y)?;
    (width != 0 && height != 0).then(|| DisplayRegion::new(x, y, width, height))
}

fn pixels(region: DisplayRegion) -> Result<PixelRect, &'static str> {
    PixelRect::new(region.x, region.y, region.width, region.height).map_err(IR)
}

/// The textures of one window size.
struct Layers {
    window: (u32, u32),
    /// Where the content is in the window.
    area: DisplayRegion,
    /// The parts of the content inside the window's rounded corners.
    visible: Vec<DisplayRegion>,
    /// The screen of the instance. It stays when a guest reuses its images.
    content: TextureId,
    /// The rendered window frame, transparent where the content shows.
    frame: TextureId,
    targets: Vec<(TextureId, Image)>,
    vertices: ir::BufferId,
}

struct State {
    table: Rc<ResourceTable>,
    commands: Commands,
    replace: ir::RenderPipelineId,
    under: ir::RenderPipelineId,
    sampler: ir::SamplerId,
    layers: Option<Layers>,
    /// Guest images that have been presented.
    sources: BTreeMap<u64, (TextureId, Image)>,
    /// What changed in the window since the last [`Display::take_damage`].
    damage: Option<DisplayRegion>,
}

pub struct Display(RefCell<State>);

impl Display {
    pub(crate) fn new(host: &Host) -> Result<Self, &'static str> {
        let table = Rc::new(ResourceTable::new());
        let commands = host.gpu().create_commands(table.clone())?;
        let define = |blend, sample| {
            let layout = ir::VertexBufferLayout::new(
                (FLOATS_PER_VERTEX * 4) as u32,
                vec![
                    ir::VertexAttribute::new(0, VertexFormat::Float32x2, 0),
                    ir::VertexAttribute::new(1, VertexFormat::Float32x2, 8),
                ],
            )?;
            let desc = ir::RenderPipelineDesc::new(
                ir::TextureFormat::Bgra8Unorm,
                ir::PrimitiveTopology::TriangleList,
                layout,
                FragmentProgram::Texture(sample),
                blend,
                ir::RasterState::new(ir::CullMode::None, ir::FrontFace::CounterClockwise),
            )?;
            Ok(table.define_render_pipeline(desc)?.id())
        };
        // The frame has straight alpha; the window server takes premultiplied
        // pixels.
        let premultiply = BlendState::new(
            BlendComponent::new(BlendFactor::SourceAlpha, BlendFactor::Zero, BlendOp::Add),
            BlendComponent::new(BlendFactor::One, BlendFactor::Zero, BlendOp::Add),
        );
        let replace = define(premultiply, TextureSampleMode::Rgba).map_err(IR)?;
        // Pixels already drawn stay in front.
        let behind = BlendComponent::new(
            BlendFactor::OneMinusDestinationAlpha,
            BlendFactor::One,
            BlendOp::Add,
        );
        let under = define(
            BlendState::new(behind, behind),
            TextureSampleMode::RgbIgnoreAlpha,
        )
        .map_err(IR)?;
        let sampler = table
            .define_sampler(ir::SamplerDesc::new(
                FilterMode::Nearest,
                FilterMode::Nearest,
                AddressMode::ClampToEdge,
                AddressMode::ClampToEdge,
            ))
            .map_err(IR)?
            .id();
        Ok(Self(RefCell::new(State {
            table,
            commands,
            replace,
            under,
            sampler,
            layers: None,
            sources: BTreeMap::new(),
            damage: None,
        })))
    }

    /// Lay the window out anew. The screen keeps its pixels; the frame has to
    /// be written again, and every target drawn.
    pub(crate) fn resize(
        &self,
        host: &Host,
        window: (u32, u32),
        area: DisplayRegion,
        clip: impl Iterator<Item = DisplayRegion>,
    ) -> Result<(), &'static str> {
        let mut state = self.0.borrow_mut();
        let state = &mut *state;
        let table = state.table.clone();
        let visible: Vec<_> = clip.filter_map(|band| intersection(band, area)).collect();
        let content = define_texture(
            &table,
            (area.width, area.height),
            TextureUsage::SAMPLED
                | TextureUsage::RENDER_ATTACHMENT
                | TextureUsage::COPY_SRC
                | TextureUsage::COPY_DST,
        )?;
        let frame = define_texture(
            &table,
            window,
            TextureUsage::SAMPLED | TextureUsage::COPY_DST,
        )?;
        let usage = TextureUsage::RENDER_ATTACHMENT | TextureUsage::PRESENT;
        let mut targets = Vec::with_capacity(TARGETS);
        for _ in 0..TARGETS {
            let image = host.gpu().create_image(window.0, window.1)?;
            let texture = define_texture(&table, window, usage)?;
            state.commands.map(texture, usage, &image)?;
            targets.push((texture, image));
        }
        let vertices = ir::BufferDesc::new(
            ((visible.len() + 1) * QUAD_BYTES) as u64,
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        )
        .and_then(|desc| Ok(table.define_buffer(desc)?.id()))
        .map_err(IR)?;

        let mut encoder = CommandEncoder::new(&table);
        let texture = table.texture_ref(content).map_err(IR)?;
        ir::RenderPassDesc::new(
            &table,
            texture,
            whole(area.width, area.height)?,
            LoadOp::Clear(Color::rgba(0.0, 0.0, 0.0, 1.0).map_err(IR)?),
            StoreOp::Store,
        )
        .and_then(|desc| encoder.begin_render_pass(desc)?.end())
        .map_err(IR)?;
        if let Some(old) = &state.layers {
            let kept = whole(
                old.area.width.min(area.width),
                old.area.height.min(area.height),
            )?;
            let old = table.texture_ref(old.content).map_err(IR)?;
            encoder
                .copy_texture_to_texture(old, kept, texture, kept)
                .map_err(IR)?;
        }
        // Nothing uses the old layers after this.
        state.commands.run(&encoder.finish().map_err(IR)?)?;
        let old = state.layers.replace(Layers {
            window,
            area,
            visible,
            content,
            frame,
            targets,
            vertices,
        });
        if let Some(old) = old {
            for (texture, _) in &old.targets {
                state.commands.unmap(*texture);
            }
            let textures = old.targets.iter().map(|(texture, _)| *texture);
            for texture in textures.chain([old.content, old.frame]) {
                state.release(texture);
            }
            let _ = state.commands.resources.release_buffer(old.vertices);
            let _ = table.release_buffer(old.vertices);
        }
        state.damage = Some(DisplayRegion::new(0, 0, window.0, window.1));
        Ok(())
    }

    /// Replace the first `height` rows of the window frame.
    pub(crate) fn write_frame(&self, pixels: &[u8], height: u32) -> Result<(), &'static str> {
        let mut state = self.0.borrow_mut();
        let layers = state.layers()?;
        let (texture, width) = (layers.frame, layers.window.0);
        let rows = DisplayRegion::new(0, 0, width, height);
        state.write(texture, rows, pixels)?;
        state.damage = Some(union(state.damage, rows));
        Ok(())
    }

    /// Replace a part of the screen, for a guest that draws with its CPU.
    pub(crate) fn write_content(
        &self,
        region: DisplayRegion,
        pixels: &[u8],
    ) -> Result<(), &'static str> {
        let mut state = self.0.borrow_mut();
        let texture = state.layers()?.content;
        state.write(texture, region, pixels)?;
        state.damage_content(region)
    }

    /// Copy what a guest presents to the screen. The fence frees its image.
    pub(super) fn present(
        &self,
        id: u64,
        image: &Image,
        rect: Rect,
    ) -> Result<Option<Fence>, &'static str> {
        let mut state = self.0.borrow_mut();
        let (content, area) = {
            let layers = state.layers()?;
            (layers.content, layers.area)
        };
        // Until the guest follows a new window size, the rest stays black.
        let Some(region) = intersection(
            DisplayRegion::new(rect.x, rect.y, rect.width, rect.height),
            DisplayRegion::new(0, 0, area.width, area.height),
        ) else {
            return Ok(None);
        };
        let table = state.table.clone();
        let source = match state.sources.get(&id) {
            Some((texture, _)) => *texture,
            None => {
                let usage = TextureUsage::RENDER_ATTACHMENT | TextureUsage::COPY_SRC;
                let texture = define_texture(&table, (image.width(), image.height()), usage)?;
                if let Err(error) = state.commands.map(texture, usage, image) {
                    state.release(texture);
                    return Err(error);
                }
                state.sources.insert(id, (texture, image.clone()));
                texture
            }
        };
        let mut encoder = CommandEncoder::new(&table);
        let area = pixels(region)?;
        encoder
            .copy_texture_to_texture(
                table.texture_ref(source).map_err(IR)?,
                area,
                table.texture_ref(content).map_err(IR)?,
                area,
            )
            .map_err(IR)?;
        let fence = state.commands.submit(&encoder.finish().map_err(IR)?)?;
        state.damage_content(region)?;
        Ok(fence)
    }

    pub(super) fn forget(&self, id: u64) {
        let mut state = self.0.borrow_mut();
        if let Some((texture, _)) = state.sources.remove(&id) {
            state.commands.unmap(texture);
            state.release(texture);
        }
    }

    pub(crate) fn take_damage(&self) -> Option<DisplayRegion> {
        self.0.borrow_mut().damage.take()
    }

    /// The image of a target, to hand to the window server.
    pub(crate) fn target(&self, index: usize) -> Result<Image, &'static str> {
        Ok(self.0.borrow().layers()?.targets[index].1.clone())
    }

    /// Draw `damage` of the window to a target, which must hold the rest.
    pub(crate) fn compose(
        &self,
        index: usize,
        damage: DisplayRegion,
    ) -> Result<Fence, &'static str> {
        let mut state = self.0.borrow_mut();
        let table = state.table.clone();
        let layers = state.layers()?;
        let (width, height) = layers.window;
        let area = layers.area;
        let window = DisplayRegion::new(0, 0, width, height);
        let mut vertices = Vec::with_capacity((layers.visible.len() + 1) * QUAD_BYTES);
        quad(&mut vertices, layers.window, damage, window);
        let mut parts = 0;
        for part in &layers.visible {
            if let Some(part) = intersection(*part, damage) {
                quad(&mut vertices, layers.window, part, area);
                parts += 1;
            }
        }

        let buffer = table.buffer_ref(layers.vertices).map_err(IR)?;
        let target = table.texture_ref(layers.targets[index].0).map_err(IR)?;
        let frame = table.texture_ref(layers.frame).map_err(IR)?;
        let content = table.texture_ref(layers.content).map_err(IR)?;
        let sampler = table.sampler_ref(state.sampler).map_err(IR)?;
        let replace = table.render_pipeline_ref(state.replace).map_err(IR)?;
        let under = table.render_pipeline_ref(state.under).map_err(IR)?;
        let uniforms = ir::DrawUniforms::new(
            ir::Transform::identity(),
            Color::rgba(1.0, 1.0, 1.0, 1.0).map_err(IR)?,
        );
        let damage = pixels(damage)?;
        let mut encoder = CommandEncoder::new(&table);
        let mut record = || {
            encoder.write_buffer(buffer, 0, &vertices)?;
            let desc =
                ir::RenderPassDesc::new(&table, target, damage, LoadOp::Load, StoreOp::Store)?;
            let mut pass = encoder.begin_render_pass(desc)?;
            pass.set_scissor(Some(damage))?;
            pass.set_vertex_buffer(buffer, 0)?;
            pass.set_pipeline(replace)?;
            pass.set_texture(frame)?;
            pass.set_sampler(sampler)?;
            pass.set_uniforms(uniforms)?;
            pass.draw(VERTICES_PER_QUAD as u32, 0)?;
            if parts != 0 {
                pass.set_pipeline(under)?;
                pass.set_texture(content)?;
                pass.draw((parts * VERTICES_PER_QUAD) as u32, VERTICES_PER_QUAD as u32)?;
            }
            pass.end()
        };
        record().map_err(IR)?;
        let commands = encoder.finish().map_err(IR)?;
        state
            .commands
            .submit(&commands)?
            .ok_or("SGFX submission has no receipt")
    }
}

impl State {
    fn layers(&self) -> Result<&Layers, &'static str> {
        self.layers.as_ref().ok_or("The window has no size yet")
    }
    fn damage_content(&mut self, region: DisplayRegion) -> Result<(), &'static str> {
        let area = self.layers()?.area;
        let region = DisplayRegion::new(
            area.x + region.x,
            area.y + region.y,
            region.width,
            region.height,
        );
        self.damage = Some(union(self.damage, region));
        Ok(())
    }
    fn write(
        &mut self,
        texture: TextureId,
        region: DisplayRegion,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        let table = self.table.clone();
        let mut encoder = CommandEncoder::new(&table);
        let write = ir::TextureWrite::new(pixels(region)?, region.width * 4, bytes).map_err(IR)?;
        encoder
            .write_texture(table.texture_ref(texture).map_err(IR)?, write)
            .map_err(IR)?;
        self.commands.submit(&encoder.finish().map_err(IR)?)?;
        Ok(())
    }
    fn release(&mut self, texture: TextureId) {
        let _ = self.commands.resources.release_texture(texture);
        let _ = self.table.release_texture(texture);
    }
}

/// Add `part` of the window, showing the texture that covers `whole` of it.
fn quad(out: &mut Vec<u8>, window: (u32, u32), part: DisplayRegion, whole: DisplayRegion) {
    let corner = |right: bool, bottom: bool| {
        let x = part.x + if right { part.width } else { 0 };
        let y = part.y + if bottom { part.height } else { 0 };
        [
            x as f32 * 2.0 / window.0 as f32 - 1.0,
            1.0 - y as f32 * 2.0 / window.1 as f32,
            (x - whole.x) as f32 / whole.width as f32,
            (y - whole.y) as f32 / whole.height as f32,
        ]
    };
    let (a, b) = (corner(false, false), corner(true, false));
    let (c, d) = (corner(false, true), corner(true, true));
    for value in [a, c, b, b, c, d].into_iter().flatten() {
        out.extend_from_slice(&value.to_le_bytes());
    }
}
