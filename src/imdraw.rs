use crate::gfx;
use crate::slug;
use gfx::Buffer;
use gfx::CmdBuf;
use gfx::Texture;

use maths::prelude::*;

bitflags! {
    /// Alignment flags for `ImDraw::add_text_2d`. With no flags the position is the top left of the text and each
    /// line is left justified
    pub struct TextFlags: u32 {
        const NONE = 0;
        /// Position is the horizontal centre of the text block
        const ALIGN_CENTRE = 1<<0;
        /// Position is the right edge of the text block
        const ALIGN_RIGHT = 1<<1;
        /// Position is the vertical middle of the text block
        const ALIGN_MIDDLE = 1<<2;
        /// Position is the bottom of the text block (the last line's descender)
        const ALIGN_BOTTOM = 1<<3;
        /// Position is the first line's baseline
        const ALIGN_BASELINE = 1<<4;
        /// Lines of multi-line text are centred within the block
        const JUSTIFY_CENTRE = 1<<5;
        /// Lines of multi-line text are right justified within the block
        const JUSTIFY_RIGHT = 1<<6;
    }
}

/// The single font used for text, compiled for Slug with its curve and band textures
struct ImDrawFont<D: gfx::Device> {
    font: slug::SlugFont,
    curve_texture: D::Texture,
    band_texture: D::Texture
}

/// Per in-flight frame gpu buffers for text and how many elements they can hold
struct TextBuffers<D: gfx::Device> {
    vertices: D::Buffer,
    indices: D::Buffer,
    vertex_capacity: usize,
    index_capacity: usize
}

/// Text quads waiting to be submitted and the gpu buffers they're submitted to
struct ImDrawText<D: gfx::Device> {
    font: Option<ImDrawFont<D>>,
    vertices: Vec<slug::SlugVertex>,
    indices: Vec<u32>,
    gpu_data: Vec<TextBuffers<D>>,
    index_count: u32
}

/// A coherent cpu/gpu buffer back by multiple gpu buffers to allow cpu writes while gpu is inflight 
struct DynamicBuffer<D: gfx::Device> {
    cpu_data: Vec<f32>,
    gpu_data: Vec<D::Buffer>,
    gpu_data_size: Vec<usize>,
    vertex_count: u32
}

/// 2d vertex with position and colour
#[repr(C)]
struct ImDrawVertex2d {
    _position: [f32; 2],
    _color: [f32; 4],
}

/// 3d vertex with position and colour
#[repr(C)]
struct ImDrawVertex3d {
    _position: [f32; 3],
    _color: [f32; 4],
}

/// Information to create an instance of ImDraw
pub struct ImDrawInfo {
    pub initial_buffer_size_2d: usize,
    pub initial_buffer_size_3d: usize
}

/// Immediate mode primitive drawing API struct
pub struct ImDraw<D: gfx::Device> {
    vertices_2d: DynamicBuffer<D>,
    vertices_3d: DynamicBuffer<D>,
    text: ImDrawText<D>
}

/// Immediate mode primitive drawing API implementation
impl<D> ImDraw<D> where D: gfx::Device {
    fn new_buffer_2d_info(num_elements: usize) -> gfx::BufferInfo {
        gfx::BufferInfo {
            usage: gfx::BufferUsage::VERTEX,
            cpu_access: gfx::CpuAccessFlags::WRITE,
            format: gfx::Format::Unknown,
            stride: std::mem::size_of::<ImDrawVertex2d>(),
            num_elements,
            initial_state: gfx::ResourceState::VertexConstantBuffer
        }
    }

    fn new_buffer_3d_info(num_elements: usize) -> gfx::BufferInfo {
        gfx::BufferInfo {
            usage: gfx::BufferUsage::VERTEX,
            cpu_access: gfx::CpuAccessFlags::WRITE,
            format: gfx::Format::Unknown,
            stride: std::mem::size_of::<ImDrawVertex3d>(),
            num_elements,
            initial_state: gfx::ResourceState::VertexConstantBuffer
        }
    }

    pub fn create(info: &ImDrawInfo) -> Result<Self, super::Error> {
        Ok(ImDraw {
            vertices_2d: DynamicBuffer {
                cpu_data: Vec::with_capacity(info.initial_buffer_size_2d),
                gpu_data: Vec::new(),
                gpu_data_size: Vec::new(),
                vertex_count: 0
            },
            vertices_3d: DynamicBuffer {
                cpu_data: Vec::with_capacity(info.initial_buffer_size_3d),
                gpu_data: Vec::new(),
                gpu_data_size: Vec::new(),
                vertex_count: 0
            },
            text: ImDrawText {
                font: None,
                vertices: Vec::new(),
                indices: Vec::new(),
                gpu_data: Vec::new(),
                index_count: 0
            }
        })
    }

    /// Compiles the font used by `add_text_2d` from ttf / otf `font_data`, replacing any previous font. Printable
    /// ascii and latin-1 are compiled. The textures' shader resource views go in `heap`, which must be the heap passed
    /// to `draw_text`
    pub fn load_font(&mut self, device: &mut D, heap: &mut D::Heap, font_data: &[u8]) -> Result<(), super::Error> {
        let font = slug::SlugFont::from_ttf(font_data, (' '..='~').chain('\u{a0}'..='\u{ff}'))?;
        let (curve_texture, band_texture) = font.create_textures(device, Some(heap))?;
        self.text.font = Some(ImDrawFont { font, curve_texture, band_texture });
        Ok(())
    }

    /// Size of `text` drawn at `size` pixels with `add_text_2d`, zero when no font is loaded
    pub fn measure_text_2d(&self, text: &str, size: f32) -> Vec2f {
        let Some(font) = &self.text.font else { return Vec2f::zero() };
        let font = &font.font;
        let lines = text.split('\n').count() as f32;
        let height = (font.ascender - font.descender + (lines - 1.0) * font.line_height()) * size;
        vec2f(font.measure(text, size), height)
    }

    /// Adds `text` at `pos` in pixels from the top left of the viewport with y down, `size` is the em size in pixels.
    /// `flags` choose which point of the text block `pos` is and how lines are justified, `\n` starts a new line.
    /// Does nothing when no font is loaded, see `load_font`
    pub fn add_text_2d(&mut self, text: &str, pos: Vec2f, size: f32, col: Vec4f, flags: TextFlags) {
        let block = self.measure_text_2d(text, size);
        let Some(font) = &self.text.font else { return };
        let font = &font.font;

        let x = if flags.contains(TextFlags::ALIGN_CENTRE) {
            pos.x - block.x * 0.5
        }
        else if flags.contains(TextFlags::ALIGN_RIGHT) {
            pos.x - block.x
        }
        else {
            pos.x
        };

        let ascent = font.ascender * size;
        let top = if flags.contains(TextFlags::ALIGN_MIDDLE) {
            pos.y - block.y * 0.5
        }
        else if flags.contains(TextFlags::ALIGN_BOTTOM) {
            pos.y - block.y
        }
        else if flags.contains(TextFlags::ALIGN_BASELINE) {
            pos.y - ascent
        }
        else {
            pos.y
        };

        let justify = if flags.contains(TextFlags::JUSTIFY_CENTRE) {
            0.5
        }
        else if flags.contains(TextFlags::JUSTIFY_RIGHT) {
            1.0
        }
        else {
            0.0
        };

        // slug lays out with y up, so glyphs go in at -y and the projection in `draw_text` flips back to y down
        let colour = [col.x * col.w, col.y * col.w, col.z * col.w, col.w];
        let mut baseline = top + ascent;
        for line in text.split('\n') {
            let line_x = x + (block.x - font.measure(line, size)) * justify;
            font.layout(line, [line_x, -baseline], size, colour, &mut self.text.vertices, &mut self.text.indices);
            baseline += font.line_height() * size;
        }
    }

    fn create_text_buffers(device: &mut D, num_vertices: usize, num_indices: usize)
        -> Result<TextBuffers<D>, super::Error> {
        let vertices = device.create_buffer::<u8>(&gfx::BufferInfo {
            usage: gfx::BufferUsage::VERTEX,
            cpu_access: gfx::CpuAccessFlags::WRITE,
            format: gfx::Format::Unknown,
            stride: std::mem::size_of::<slug::SlugVertex>(),
            num_elements: num_vertices,
            initial_state: gfx::ResourceState::VertexConstantBuffer
        }, None)?;
        let indices = device.create_buffer::<u8>(&gfx::BufferInfo {
            usage: gfx::BufferUsage::INDEX,
            cpu_access: gfx::CpuAccessFlags::WRITE,
            format: gfx::Format::R32u,
            stride: std::mem::size_of::<u32>(),
            num_elements: num_indices,
            initial_state: gfx::ResourceState::IndexBuffer
        }, None)?;
        Ok(TextBuffers { vertices, indices, vertex_capacity: num_vertices, index_capacity: num_indices })
    }

    fn submit_text(&mut self, device: &mut D, buffer_index: usize) -> Result<(), super::Error> {
        let text = &mut self.text;
        text.index_count = text.indices.len() as u32;
        if !text.indices.is_empty() {
            let (nv, ni) = (text.vertices.len(), text.indices.len());
            while buffer_index >= text.gpu_data.len() {
                text.gpu_data.push(Self::create_text_buffers(device, nv, ni)?);
            }
            let buffers = &mut text.gpu_data[buffer_index];
            if nv > buffers.vertex_capacity || ni > buffers.index_capacity {
                // grow with some headroom so text that changes every frame doesn't reallocate every frame
                *buffers = Self::create_text_buffers(device, nv.max(buffers.vertex_capacity * 2),
                    ni.max(buffers.index_capacity * 2))?;
            }
            buffers.vertices.update(0, text.vertices.as_slice())?;
            buffers.indices.update(0, text.indices.as_slice())?;
        }
        text.vertices.clear();
        text.indices.clear();
        Ok(())
    }

    pub fn add_vertex_2d(&mut self, v: Vec2f, col: Vec4f) {
        // push position
        for i in 0..2 {
            self.vertices_2d.cpu_data.push(v[i])
        }
        // push colour
        for i in 0..4 {
            self.vertices_2d.cpu_data.push(col[i])
        }
    }

    pub fn add_line_2d(&mut self, start: Vec2f, end: Vec2f, col: Vec4f) {
        self.add_vertex_2d(start, col);
        self.add_vertex_2d(end, col);
    }

    pub fn add_tri_2d(&mut self, p1: Vec2f, p2: Vec2f, p3: Vec2f, col: Vec4f) {
        // edge 1
        self.add_vertex_2d(p1, col);
        self.add_vertex_2d(p2, col);
        // edge 2
        self.add_vertex_2d(p2, col);
        self.add_vertex_2d(p3, col);
        // edge 3
        self.add_vertex_2d(p3, col);
        self.add_vertex_2d(p1, col);
    }

    pub fn add_rect_2d(&mut self, p: Vec2f, size: Vec2f, col: Vec4f) {
        let p1 = p + Vec2f::new(size.x, 0.0);
        let p2 = p + size;
        let p3 = p + Vec2f::new(0.0, size.y);
        // edge 1
        self.add_vertex_2d(p, col);
        self.add_vertex_2d(p1, col);
        // edge 2
        self.add_vertex_2d(p1, col);
        self.add_vertex_2d(p2, col);
        // edge 3
        self.add_vertex_2d(p2, col);
        self.add_vertex_2d(p3, col);
        // edge 4
        self.add_vertex_2d(p3, col);
        self.add_vertex_2d(p, col);
    }

    pub fn add_vertex_3d(&mut self, v: Vec3f, col: Vec4f) {
        // push position
        for i in 0..3 {
            self.vertices_3d.cpu_data.push(v[i])
        }
        // push colour
        for i in 0..4 {
            self.vertices_3d.cpu_data.push(col[i])
        }
    }

    pub fn add_line_3d(&mut self, start: Vec3f, end: Vec3f, col: Vec4f) {
        self.add_vertex_3d(start, col);
        self.add_vertex_3d(end, col);
    }

    pub fn add_point_3d(&mut self, pos: Vec3f, size: f32, col: Vec4f) {
        self.add_line_3d(pos - Vec3f::unit_x() * size, pos + Vec3f::unit_x() * size, col);
        self.add_line_3d(pos - Vec3f::unit_y() * size, pos + Vec3f::unit_y() * size, col);
        self.add_line_3d(pos - Vec3f::unit_z() * size, pos + Vec3f::unit_z() * size, col);
    }

    pub fn add_circle_3d_xz(&mut self, pos: Vec3f, radius: f32, col: Vec4f) {
        let segs = 16;
        let step = (f32::pi() * 2.0) / segs as f32;
        for i in 0..16 {
            let ix = i as f32 * step;
            let iy = (i + 1) as f32 * step;
            self.add_line_3d(pos + Vec3f::new(f32::sin(ix), 0.0, f32::cos(ix)) * radius, 
                pos + Vec3f::new(f32::sin(iy), 0.0, f32::cos(iy)) * radius, col);
        }
    }

    /// Add a 3D aabb from `aabb_min` to `aabb_max` with designated colour `col`
    pub fn add_aabb_3d(&mut self, aabb_min: Vec3f, aabb_max: Vec3f, col: Vec4f) {
        self.add_line_3d(vec3f(aabb_min.x, aabb_min.y, aabb_min.z), vec3f(aabb_max.x, aabb_min.y, aabb_min.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_min.y, aabb_min.z), vec3f(aabb_min.x, aabb_min.y, aabb_max.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_min.y, aabb_max.z), vec3f(aabb_max.x, aabb_min.y, aabb_max.z), col);
        self.add_line_3d(vec3f(aabb_max.x, aabb_min.y, aabb_max.z), vec3f(aabb_max.x, aabb_min.y, aabb_min.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_max.y, aabb_min.z), vec3f(aabb_max.x, aabb_max.y, aabb_min.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_max.y, aabb_min.z), vec3f(aabb_min.x, aabb_max.y, aabb_max.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_max.y, aabb_max.z), vec3f(aabb_max.x, aabb_max.y, aabb_max.z), col);
        self.add_line_3d(vec3f(aabb_max.x, aabb_max.y, aabb_max.z), vec3f(aabb_max.x, aabb_max.y, aabb_min.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_min.y, aabb_min.z), vec3f(aabb_min.x, aabb_max.y, aabb_min.z), col);
        self.add_line_3d(vec3f(aabb_max.x, aabb_min.y, aabb_min.z), vec3f(aabb_max.x, aabb_max.y, aabb_min.z), col);
        self.add_line_3d(vec3f(aabb_max.x, aabb_min.y, aabb_max.z), vec3f(aabb_max.x, aabb_max.y, aabb_max.z), col);
        self.add_line_3d(vec3f(aabb_min.x, aabb_min.y, aabb_max.z), vec3f(aabb_min.x, aabb_max.y, aabb_max.z), col);
    }

    /// Add a 3D obb from corners `obb` where the corners are formed of 0-3 front face, 4-7 back-face with designated colour `col`
    pub fn add_obb_3d(&mut self, obb: Vec<Vec3f>, col: Vec4f) {
        self.add_line_3d(vec3f(obb[0].x, obb[0].y, obb[0].z), vec3f(obb[1].x, obb[1].y, obb[1].z), col);
        self.add_line_3d(vec3f(obb[1].x, obb[1].y, obb[1].z), vec3f(obb[2].x, obb[2].y, obb[2].z), col);
        self.add_line_3d(vec3f(obb[2].x, obb[2].y, obb[2].z), vec3f(obb[3].x, obb[3].y, obb[3].z), col);
        self.add_line_3d(vec3f(obb[3].x, obb[3].y, obb[3].z), vec3f(obb[0].x, obb[0].y, obb[0].z), col);
        self.add_line_3d(vec3f(obb[4].x, obb[4].y, obb[4].z), vec3f(obb[5].x, obb[5].y, obb[5].z), col);
        self.add_line_3d(vec3f(obb[5].x, obb[5].y, obb[5].z), vec3f(obb[6].x, obb[6].y, obb[6].z), col);
        self.add_line_3d(vec3f(obb[6].x, obb[6].y, obb[6].z), vec3f(obb[7].x, obb[7].y, obb[7].z), col);
        self.add_line_3d(vec3f(obb[7].x, obb[7].y, obb[7].z), vec3f(obb[4].x, obb[4].y, obb[4].z), col);
        self.add_line_3d(vec3f(obb[4].x, obb[4].y, obb[4].z), vec3f(obb[0].x, obb[0].y, obb[0].z), col);
        self.add_line_3d(vec3f(obb[5].x, obb[5].y, obb[5].z), vec3f(obb[1].x, obb[1].y, obb[1].z), col);
        self.add_line_3d(vec3f(obb[6].x, obb[6].y, obb[6].z), vec3f(obb[2].x, obb[2].y, obb[2].z), col);
        self.add_line_3d(vec3f(obb[7].x, obb[7].y, obb[7].z), vec3f(obb[3].x, obb[3].y, obb[3].z), col);
    }

    pub fn add_frustum(&mut self, view_proj: Mat4f, col: Vec4f) {
        let corners = view_proj.get_frustum_corners();
        let mut obb = Vec::new();
        for c in corners {
            obb.push(c);
        }

        self.add_line_3d(obb[0], obb[1], col);
        self.add_line_3d(obb[1], obb[3], col);
        self.add_line_3d(obb[3], obb[2], col);
        self.add_line_3d(obb[2], obb[0], col);

        self.add_line_3d(obb[4], obb[5], col);
        self.add_line_3d(obb[5], obb[7], col);
        self.add_line_3d(obb[7], obb[6], col);
        self.add_line_3d(obb[6], obb[4], col);
        
        self.add_line_3d(obb[0], obb[4], col);
        self.add_line_3d(obb[1], obb[5], col);
        self.add_line_3d(obb[2], obb[6], col);
        self.add_line_3d(obb[3], obb[7], col);
    }

    pub fn submit(&mut self, device: &mut D, buffer_index: usize) -> Result<(), super::Error> {
        if !self.vertices_2d.cpu_data.is_empty() {
            let num_elems = self.vertices_2d.cpu_data.len() / 6;
            while buffer_index >= self.vertices_2d.gpu_data.len() {
                // push a new buffer
                self.vertices_2d.gpu_data.push(
                    device.create_buffer::<u8>(&Self::new_buffer_2d_info(num_elems), None)?
                );
                self.vertices_2d.gpu_data_size.push(num_elems);
            }
            if num_elems > self.vertices_2d.gpu_data_size[buffer_index] {
                // resize buffer
                self.vertices_2d.gpu_data[buffer_index] = device.create_buffer::<u8>(
                    &Self::new_buffer_2d_info(num_elems), None)?;
            }
            // update buffer
            self.vertices_2d.gpu_data[buffer_index].update(0, self.vertices_2d.cpu_data.as_slice())?;
            self.vertices_2d.gpu_data_size[buffer_index] = num_elems;
            self.vertices_2d.vertex_count = num_elems as u32;
            self.vertices_2d.cpu_data.clear();
        }
        if !self.vertices_3d.cpu_data.is_empty() {
            let num_elems = self.vertices_3d.cpu_data.len() / 7;
            while buffer_index >= self.vertices_3d.gpu_data.len() {
                // push a new buffer
                self.vertices_3d.gpu_data.push(
                    device.create_buffer::<u8>(&Self::new_buffer_3d_info(num_elems), None)?
                );
                self.vertices_3d.gpu_data_size.push(num_elems);
            }
            if num_elems > self.vertices_3d.gpu_data_size[buffer_index] {
                // resize buffer
                self.vertices_3d.gpu_data[buffer_index] = device.create_buffer::<u8>(
                    &Self::new_buffer_3d_info(num_elems), None)?;
            }
            // update buffer
            self.vertices_3d.gpu_data[buffer_index].update(0, self.vertices_3d.cpu_data.as_slice())?;
            self.vertices_3d.gpu_data_size[buffer_index] = num_elems;
            self.vertices_3d.vertex_count = num_elems as u32;
            self.vertices_3d.cpu_data.clear();
        }
        self.submit_text(device, buffer_index)?;
        Ok(())
    }

    pub fn draw_2d(&mut self, cmd: &mut D::CmdBuf, buffer_index: usize) {
        if buffer_index < self.vertices_2d.gpu_data.len() {
            cmd.set_vertex_buffer(&self.vertices_2d.gpu_data[buffer_index], 0);
            cmd.draw_instanced(self.vertices_2d.vertex_count, 1, 0, 0);
        }
    }

    /// Draws the text added with `add_text_2d`, `pipeline` is the `slug_text` pipeline from `shaders/slug`, `heap` is
    /// the heap passed to `load_font` and `viewport` is the viewport size in pixels. Unlike `draw_2d` and `draw_3d`
    /// this sets the pipeline and its constants itself, since text is always in viewport pixels
    pub fn draw_text(&mut self, cmd: &mut D::CmdBuf, pipeline: &D::RenderPipeline, heap: &D::Heap, viewport: Vec2f,
        buffer_index: usize) where D::RenderPipeline: gfx::Pipeline {
        let Some(font) = &self.text.font else { return };
        if self.text.index_count == 0 || buffer_index >= self.text.gpu_data.len() {
            return;
        }

        // pixels y down from the top left, the text is laid out at -y
        let (w, h) = (viewport.x, viewport.y);
        let params = slug::SlugParams {
            matrix: [
                [2.0 / w, 0.0, 0.0, -1.0],
                [0.0, 2.0 / h, 0.0, 1.0],
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0, 1.0]
            ],
            viewport: [w, h, 0.0, 0.0]
        };

        // curve_tex is t0 and band_tex is t1 in slug.hlsl
        cmd.set_render_pipeline(pipeline);
        cmd.set_heap(pipeline, heap);
        cmd.set_binding(pipeline, 0, 0, gfx::DescriptorType::ShaderResource, heap,
            font.curve_texture.get_srv_index().unwrap());
        cmd.set_binding(pipeline, 1, 0, gfx::DescriptorType::ShaderResource, heap,
            font.band_texture.get_srv_index().unwrap());
        cmd.push_render_constants(pipeline, 0, 0, gfx::num_32bit_constants(&params), 0, gfx::as_u8_slice(&params));

        let buffers = &self.text.gpu_data[buffer_index];
        cmd.set_index_buffer(&buffers.indices);
        cmd.set_vertex_buffer(&buffers.vertices, 0);
        cmd.draw_indexed_instanced(self.text.index_count, 1, 0, 0, 0);
    }

    pub fn draw_3d(&mut self, cmd: &mut D::CmdBuf, buffer_index: usize) {
        if buffer_index < self.vertices_3d.gpu_data.len() {
            cmd.set_vertex_buffer(&self.vertices_3d.gpu_data[buffer_index], 0);
            cmd.draw_instanced(self.vertices_3d.vertex_count, 1, 0, 0);
        }
    }
}