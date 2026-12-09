use crate::gfx;
use crate::gfx::ReadBackRequest;
use crate::os;
use crate::imgui;
use crate::plugin::PluginInstance;
use crate::pmfx;
use crate::imdraw;
use crate::primitives;
use crate::plugin;
use crate::reloader;
use crate::image;
use crate::av::VideoRecorder;

use gfx::{SwapChain, CmdBuf, Texture, RenderPass, Heap};

use os::Window;
use imgui::UserInterface;
use plugin::PluginReloadResponder;
use reloader::Reloader;

use serde::{Deserialize, Serialize};

use std::path::PathBuf;
use std::collections::{HashMap, VecDeque};
use std::time::SystemTime;

use maths::vec::vec4f;

const STATUS_BAR_HEIGHT : f32 = 10.0;

/// Information to create a hotline context which will create an app, window, device.
pub struct HotlineInfo {
    /// Name for the app and window title
    pub name: String,
    /// Window rect {pos_x pos_y, width, height}
    pub window_rect: os::Rect<i32>,
    /// Signify if the app is DPI aware or not
    pub dpi_aware: bool,
    /// Clear colour of the default swap chain
    pub clear_colour: Option<gfx::ClearColour>,
    /// Optional name of gpu adaptor, use None for the default / primary device
    pub adapter_name: Option<String>,
    /// Number of buffers in the swap chain (2 for double buffered, 3 for tripple etc)
    pub num_buffers: u32,
    /// Size of the default device heap for shader resources (textures, buffers, etc)
    pub shader_heap_size: usize,
    /// Size of the default device heap for render targets
    pub render_target_heap_size: usize,
    /// Size of the default device heap for depth stencil targets
    pub depth_stencil_heap_size: usize,
    /// Optional user config, the default will be automatically located in the file system, this allows to override the launch configuration
    pub user_config: Option<UserConfig>,
    /// Load the plugins from the previous session in the user config. When false the previous session's plugins are
    /// cleared, so only plugins added with `add_plugin_lib` are loaded and saved
    pub load_session_plugins: bool,
    /// Start in fullscreen mode, where the main view is drawn straight to the window without the imgui ui
    pub fullscreen: bool,
    /// File the user config is loaded from and saved to, relative paths are from the `target` directory. Use a
    /// separate file per app so apps sharing a target directory don't overwrite each other's sessions. `None` uses
    /// `target/user_config.json`
    pub user_config_path: Option<String>
}

/// Time structure to pass around to plugins and systems
#[derive(Clone)]
pub struct Time {
    /// Delta time in seconds since the last frame... scaled time_scale or may be paused
    pub delta: f32,
    /// A raw delta time not affected by any scaling or pausing
    pub raw_delta: f32,
    /// Delta time for the CPU update (ignoring v-sync / present cost)
    pub update_delta: f32,
    /// Accumulated delta time
    pub accumulated: f32,
    /// Smoothed delta time to reduce spikes
    pub smooth_delta: f32,
    /// System time that the last frame started
    pub frame_start: SystemTime,
    /// Control the run state of the program, pause render / update
    pub paused: bool,
    /// Control whether delta time is time or 0
    pub delta_paused: bool,
    /// Control the delta time (speed up or slo-mo)
    pub time_scale: f32,
    /// Force fixed time delta
    fixed_delta: Option<f32>
}
const SMOOTH_DELTA_FRAMES : usize = 120;

/// Time trait implementation
impl Time {
    /// Instantiates a new time initialised to 0
    fn new() -> Self {
        Self {
            delta: 0.0,
            raw_delta: 0.0,
            update_delta: 0.0,
            accumulated: 0.0,
            smooth_delta: 0.0,
            frame_start: SystemTime::now(),
            paused: false,
            delta_paused: false,
            time_scale: 1.0,
            fixed_delta: None
        }
    }
}

/// Useful defaults for quick HotlineInfo initialisation
impl Default for HotlineInfo {
    fn default() -> Self {
        HotlineInfo {
            name: "hotline".to_string(),
            window_rect: os::Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 1300
            },
            dpi_aware: true,
            clear_colour: Some(gfx::ClearColour {
                r: 0.45,
                g: 0.55,
                b: 0.60,
                a: 1.00,
            }),
            num_buffers: 2,
            adapter_name: None,
            shader_heap_size: 1024,
            render_target_heap_size: 128,
            depth_stencil_heap_size: 64,
            user_config: None,
            load_session_plugins: true,
            fullscreen: false,
            user_config_path: None
        }
    }
}

/// An in progress video recording of the `main_colour` target. Each frame copies into the read back buffer for the
/// current back buffer, the frame copied there `num_buffers` frames ago has completed and is written to the video
struct Recording<D: gfx::Device> {
    recorder: crate::av_platform::VideoRecorder,
    filepath: String,
    size: (u64, u64),
    buffers: Vec<D::Buffer>,
    /// Read back request per buffer and the frame's video time in seconds
    pending: Vec<Option<(D::ReadBackRequest, f64)>>,
    frame: usize,
    start: SystemTime,
    /// Fixed timestep at the start of the recording, frames are spaced by it instead of wall clock time
    step: Option<f64>
}

impl<D: gfx::Device> Recording<D> {
    fn frame_duration(&self) -> f64 {
        self.step.unwrap_or(1.0 / 60.0)
    }

    /// Video time of the next frame in seconds
    fn time(&self) -> f64 {
        match self.step {
            Some(step) => self.frame as f64 * step,
            None => self.start.elapsed().map_or(0.0, |d| d.as_secs_f64())
        }
    }

    /// Writes a completed read back to the video
    fn write(&mut self, request: D::ReadBackRequest, time: f64) -> Result<(), super::Error> {
        let data = request.map(&gfx::MapInfo {
            subresource: 0,
            read_start: 0,
            read_end: usize::MAX
        })?;
        let result = self.recorder.write_frame(&data, time, self.frame_duration());
        request.unmap();
        result
    }
}

/// Hotline client data members
#[repr(C)]
pub struct Client<D: gfx::Device, A: os::App> {
    pub app: A,
    pub device: D,
    pub main_window: A::Window,
    pub swap_chain: D::SwapChain,
    pub pmfx: pmfx::Pmfx<D>,
    pub cmd_buf: D::CmdBuf,
    pub imdraw: imdraw::ImDraw<D>,
    pub imgui: imgui::ImGui<D, A>,
    pub unit_quad_mesh: pmfx::Mesh<D>,
    pub user_config: UserConfig,
    pub time: Time,
    pub libs: HashMap<String, plugin::PluginLib>,
    plugins: Vec<PluginCollection>,
    delta_history: VecDeque<f32>,
    instance_name: String,
    status_bar_height: f32,
    fullscreen: bool,
    recording: Option<Recording<D>>,
    /// Where `user_config` is saved, see `HotlineInfo::user_config_path`
    user_config_path: String
}

/// Serialisable plugin
#[derive(Serialize, Deserialize, Clone)]
pub struct PluginInfo {
    pub path: String
}

/// Serialisable user configration settings and saved state
#[derive(Serialize, Deserialize, Clone)]
pub struct UserConfig {
    /// pos xy, size xy of the main window when it is not maximised, so un-maximising after a restart restores it
    pub main_window_rect: os::Rect<i32>,
    /// The main window was maximised, it is created at `main_window_rect` and then maximised
    #[serde(default)]
    pub main_window_maximised: bool,
    pub console_window_rect: Option<os::Rect<i32>>,
    pub plugins: Option<HashMap<String, PluginInfo>>,
    pub plugin_data: Option<HashMap<String, serde_json::Value>>
}

/// Internal enum to track plugin state and syncornise unloads, reloads and setups etc.
#[derive(PartialEq, Eq)]
enum PluginState {
    None,
    Reload,
    Setup,
    Unload,
}

/// Container data describing a plugin
struct PluginCollection {
    name: String,
    /// Watches and rebuilds the source of dynamic plugins, `None` for plugins linked statically
    reloader: Option<reloader::Reloader>,
    instance: PluginInstance,
    state: PluginState
}

/// Values passed on the command line as `--<name> <value>`, the arg can be passed multiple times
pub fn arg_values(name: &str) -> Vec<String> {
    let flag = format!("--{}", name);
    let mut values = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            if let Some(value) = args.next() {
                values.push(value);
            }
            else {
                println!("hotline_rs::client:: {} expects a value", flag);
            }
        }
    }
    values
}

/// Hotline `Client` implementation
impl<D, A> Client<D, A> where D: gfx::Device, A: os::App, D::RenderPipeline: gfx::Pipeline {
    /// Create a hotline context consisting of core resources
    pub fn create(info: HotlineInfo) -> Result<Self, super::Error> {
        // read user config or get defaults, the file is joined after resolving the directory as it may not exist yet
        let user_config_path = PathBuf::from(super::get_data_path(".."))
            .join(info.user_config_path.as_deref().unwrap_or("user_config.json"))
            .to_string_lossy()
            .to_string();
        let saved_user_config = if std::path::Path::new(&user_config_path).exists() {
            let user_data = std::fs::read(&user_config_path)?;
            serde_json::from_slice(&user_data).unwrap()
        }
        else {
            UserConfig {
                main_window_rect: info.window_rect,
                main_window_maximised: false,
                console_window_rect: None,
                plugin_data: Some(HashMap::new()),
                plugins: None
            }
        };

        // override by the supplied user config
        let user_config = info.user_config.unwrap_or(saved_user_config);

        // app
        let mut app = A::create(os::AppInfo {
            name: info.name.to_string(),
            num_buffers: info.num_buffers,
            dpi_aware: info.dpi_aware,
            window: false,
        });
        if let Some(console_rect) = user_config.console_window_rect {
            app.set_console_window_rect(console_rect);
        }

        // device
        let mut device = D::create(&gfx::DeviceInfo {
            adapter_name: info.adapter_name,
            shader_heap_size: info.shader_heap_size,
            render_target_heap_size: info.render_target_heap_size,
            depth_stencil_heap_size: info.depth_stencil_heap_size,
        });

        // validate saved window rect is visible on a connected monitor and clamp to keep title bar accessible
        let monitors = app.enumerate_display_monitors();
        let mut window_rect = user_config.main_window_rect;
        let target_monitor = monitors.iter().find(|m| {
            let mid_x = window_rect.x + window_rect.width / 2;
            mid_x >= m.rect.x && mid_x < m.rect.x + m.rect.width
        });
        if let Some(monitor) = target_monitor {
            // clamp position to keep the window within the monitor's work area (excludes taskbar)
            let work = &monitor.client_rect;
            window_rect.x = window_rect.x.max(work.x).min(work.x + work.width - window_rect.width);
            window_rect.y = window_rect.y.max(work.y).min(work.y + work.height - window_rect.height);
        } else {
            window_rect = info.window_rect;
        };

        // main window
        let main_window = app.create_window(os::WindowInfo {
            title: info.name.to_string(),
            rect: window_rect,
            style: os::WindowStyleFlags::NONE,
            parent_handle: None,
        });
        if user_config.main_window_maximised {
            main_window.set_maximised(true);
        }

        // swap chain
        let swap_chain_info = gfx::SwapChainInfo {
            num_buffers: info.num_buffers,
            format: gfx::Format::RGBA8n,
            clear_colour: info.clear_colour
        };
        let mut swap_chain = device.create_swap_chain::<A>(&swap_chain_info, &main_window)?;

        // imdraw
        let imdraw_info = imdraw::ImDrawInfo {
            initial_buffer_size_2d: 65535 * 1024,
            initial_buffer_size_3d: 65535 * 1024
        };
        let mut imdraw : imdraw::ImDraw<D> = imdraw::ImDraw::create(&imdraw_info).unwrap();

        // imgui
        let mut imgui_info = imgui::ImGuiInfo::<D, A> {
            device: &mut device,
            swap_chain: &mut swap_chain,
            main_window: &main_window,
            fonts: vec![
                imgui::FontInfo {
                    filepath: super::get_data_path("fonts/cousine_regular.ttf"),
                    glyph_ranges: None
                },
                imgui::FontInfo {
                    filepath: super::get_data_path("fonts/font_awesome.ttf"),
                    glyph_ranges: Some(vec![
                        [font_awesome::MINIMUM_CODEPOINT as u32, font_awesome::MAXIMUM_CODEPOINT as u32]
                    ])
                }
            ],
            monitors: app.enumerate_display_monitors()
        };
        let imgui = imgui::ImGui::create(&mut imgui_info)?;

        // pmfx
        let mut pmfx = pmfx::Pmfx::<D>::create(&mut device, info.shader_heap_size);

        // core pipelines
        pmfx.load(super::get_data_path("shaders/imdraw").as_str())?;
        pmfx.create_render_pipeline(&device, "imdraw_blit", swap_chain.get_backbuffer_pass())?;

        // imdraw text, the slug_text pipeline can be listed in a view's pipelines and drawn with imdraw.draw_text
        pmfx.load(super::get_data_path("shaders/slug").as_str())?;
        let font_data = std::fs::read(super::get_data_path("fonts/roboto_medium.ttf"))?;
        imdraw.load_font(&mut device, &mut pmfx.shader_heap, &font_data)?;

        let size = main_window.get_size();
        pmfx.update_window(&mut device, (size.x as f32, size.y as f32), "main_window")?;

        // blit pmfx
        let unit_quad_mesh = primitives::create_unit_quad_mesh(&mut device);

        // default cmd buf
        let cmd_buf = device.create_cmd_buf(info.num_buffers);

        // create a client
        let mut client = Client {
            app,
            device,
            main_window,
            swap_chain,
            cmd_buf,
            pmfx,
            imdraw,
            imgui,
            unit_quad_mesh,
            user_config: user_config.clone(),
            user_config_path,
            plugins: Vec::new(),
            libs: HashMap::new(),
            time: Time::new(),
            delta_history: VecDeque::new(),
            instance_name: info.name,
            status_bar_height: STATUS_BAR_HEIGHT,
            fullscreen: info.fullscreen,
            recording: None
        };

        // automatically load plugins from prev session
        if info.load_session_plugins {
            if let Some(plugin_info) = &user_config.plugins {
                for (name, info) in plugin_info {
                    client.add_plugin_lib(name, &info.path)
                }
            }
        }
        else {
            client.user_config.plugins = Some(HashMap::new());
        }

        Ok(client)
    }

    fn update_time(&mut self) {
        // sync to new frame time
        let prev_frame_start = self.time.frame_start;
        self.time.frame_start = SystemTime::now();
        let elapsed = prev_frame_start.elapsed();
        if let Ok(elapsed) = elapsed {
            // raw delta each frame
            self.time.raw_delta = elapsed.as_secs_f32();

            // track delta
            if !self.time.delta_paused {
                self.time.delta = elapsed.as_secs_f32() * self.time.time_scale;

                // increment accumulated
                self.time.accumulated += self.time.delta;

                // record history
                self.delta_history.push_front(self.time.delta);
                if self.delta_history.len() > SMOOTH_DELTA_FRAMES {
                    self.delta_history.pop_back();
                }

                // calculate smooth delta
                let sum : f32 = self.delta_history.iter().sum();
                self.time.smooth_delta = sum / self.delta_history.len() as f32;
            }
            else {
                // paused delta
                self.time.delta = 0.0;
                self.time.accumulated = 0.0;
                self.time.smooth_delta = 0.0;
                self.delta_history.clear();
            }
        }
    }

    /// Start a new frame syncronised to the swap chain
    pub fn new_frame(&mut self) -> Result<(), super::Error> {
        self.update_time();

        // update window and swap chain for the new frame
        self.main_window.update(&mut self.app);
        self.swap_chain.update::<A>(&mut self.device, &self.main_window, &mut self.cmd_buf);

        // reset main command buffer
        self.cmd_buf.reset(&self.swap_chain);

        // toggle fullscreen with ctrl+shift+f
        if self.app.is_key_pressed('f')
            && self.app.is_sys_key_down(os::SysKey::Ctrl)
            && self.app.is_sys_key_down(os::SysKey::Shift) {
            self.fullscreen = !self.fullscreen;
        }

        // toggle video recording with ctrl+shift+r
        if self.app.is_key_pressed('r')
            && self.app.is_sys_key_down(os::SysKey::Ctrl)
            && self.app.is_sys_key_down(os::SysKey::Shift) {
            self.toggle_recording();
        }

        // start imgui new frame. Fullscreen is the app as it ships: the imgui ui is hidden, it gets no input and has no
        // os windows of its own, so nothing in it can react to the game's input. It still runs so plugins can make
        // imgui calls, only the foreground draw list over the main view is drawn
        self.imgui.set_ui_hidden(self.fullscreen);
        self.imgui.new_frame(&mut self.app, &mut self.main_window, &mut self.device);
        if !self.fullscreen {
            self.imgui.add_main_dock(self.status_bar_height);
            self.status_bar_height = self.imgui.add_status_bar(self.status_bar_height);

            // check for focus on the dock
            let dock_input = self.imgui.main_dock_hovered();
            self.app.set_input_enabled(
                !self.imgui.want_capture_keyboard() || dock_input,
                !self.imgui.want_capture_mouse() || dock_input);
        }
        else {
            self.imgui.keep_main_dock_alive();
            self.app.set_input_enabled(true, true);
        }

        let size = self.main_window.get_size();
        self.pmfx.update_window(&mut self.device, (size.x as f32, size.y as f32), "main_window")?;

        // the main view fills the window in fullscreen, otherwise the main dock
        let size = self.get_main_view_rect().1;
        self.pmfx.update_window(&mut self.device, size, "main_dock")?;

        // start new pmfx frame
        self.pmfx.new_frame(&mut self.device, &self.swap_chain)?;

        // user config changes
        self.update_user_config_windows();

        Ok(())
    }

    /// internal function to manage tracking user config values and changes, writes to disk if change are detected
    fn save_user_config(&mut self) {
        let user_config_file_text = serde_json::to_string_pretty(&self.user_config).unwrap();
        std::fs::write(&self.user_config_path, user_config_file_text).unwrap();
    }

    /// Intenral function to save both the `user_config.json` and `imgui.ini` to a disk location, for saving re-usable presets
    fn save_configs_to_location(&mut self, path: &str) {
        let user_config_file_text = serde_json::to_string_pretty(&self.user_config).unwrap();
        let user_config_path = format!("{}/user_config.json", path);
        std::fs::File::create(&user_config_path).unwrap();
        std::fs::write(&user_config_path, user_config_file_text).unwrap();
    }

    /// internal function to manage tracking user config values and changes, writes to disk if change are detected
    fn update_user_config_windows(&mut self) {
        // track any changes and write once
        let mut invalidated = false;

        // main window pos / size and maximised state. Skip while minimised to avoid saving bad coordinates, and keep the
        // last normal rect while maximised so un-maximising restores it, the same after a restart as within a session
        if !self.main_window.is_minimised() {
            let maximised = self.main_window.is_maximised();
            if self.user_config.main_window_maximised != maximised {
                self.user_config.main_window_maximised = maximised;
                invalidated = true;
            }
            if !maximised {
                let current = self.main_window.get_window_rect();
                if self.user_config.main_window_rect != current {
                    self.user_config.main_window_rect = current;
                    invalidated = true;
                }
            }
        }

        // console window pos / size
        let console_current = self.app.get_console_window_rect();
        if console_current.width > 0 && console_current.height > 0 {
            if self.user_config.console_window_rect != Some(console_current) {
                self.user_config.console_window_rect = Some(console_current);
                invalidated = true;
            }
        }

        // write to file
        if invalidated {
            self.save_user_config();
        }
    }

    /// Returns true while the main view is being recorded to video
    pub fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    /// Starts recording the main view to `target/recordings`, or stops and finishes the current recording
    pub fn toggle_recording(&mut self) {
        let result = if self.recording.is_some() {
            self.stop_recording()
        }
        else {
            self.start_recording()
        };
        if let Err(err) = result {
            println!("hotline_rs::client: recording error: {}", err.msg);
            self.recording = None;
        }
    }

    fn start_recording(&mut self) -> Result<(), super::Error> {
        let size = self.pmfx.get_texture_2d_size("main_colour").ok_or(super::Error {
            msg: "main_colour target does not exist".to_string()
        })?;

        let output_dir = "target/recordings";
        std::fs::create_dir_all(output_dir)?;
        let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let filepath = format!("{}/{}_{}.mp4", output_dir, self.instance_name, secs);

        let step = self.time.fixed_delta.map(|step| step as f64);
        let fps = step.map_or(60, |step| maths::round(1.0 / step) as u32);
        let recorder = crate::av_platform::VideoRecorder::create(&filepath, size.0 as u32, size.1 as u32, fps)?;

        // rows of a texture read back are 256 byte aligned
        let buffer_size = gfx::align_pow2(size.0 * 4, 256) * size.1;
        let num_buffers = self.swap_chain.get_num_buffers() as usize;
        let buffers = (0..num_buffers)
            .map(|_| self.device.create_read_back_buffer(buffer_size as usize))
            .collect::<Result<Vec<_>, _>>()?;

        println!("hotline_rs::client: recording to {}", filepath);
        self.recording = Some(Recording {
            recorder,
            filepath,
            size,
            buffers,
            pending: (0..num_buffers).map(|_| None).collect(),
            frame: 0,
            start: SystemTime::now(),
            step
        });
        Ok(())
    }

    fn stop_recording(&mut self) -> Result<(), super::Error> {
        if let Some(mut recording) = self.recording.take() {
            // write the frames still in flight in the order they were recorded
            self.swap_chain.wait_for_last_frame();
            let mut pending = recording.pending.iter_mut().filter_map(|p| p.take()).collect::<Vec<_>>();
            pending.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (request, time) in pending {
                recording.write(request, time)?;
            }
            let filepath = recording.filepath.to_string();
            recording.recorder.finish()?;
            println!("hotline_rs::client: finished recording {}", filepath);
        }
        Ok(())
    }

    /// Writes the frame that was copied `num_buffers` frames ago to the video and copies `main_colour` for this frame
    fn record_frame(&mut self) -> Result<(), super::Error> {
        // a resized dock changes the target size, which the video can't follow
        let size = self.pmfx.get_texture_2d_size("main_colour");
        if self.recording.as_ref().is_some_and(|recording| Some(recording.size) != size) {
            return self.stop_recording();
        }

        if let Some(recording) = &mut self.recording {
            let bb = self.swap_chain.get_backbuffer_index() as usize;
            if let Some((request, time)) = recording.pending[bb].take() {
                if request.is_complete(&self.swap_chain) {
                    recording.write(request, time)?;
                }
                else {
                    println!("hotline_rs::client: recording dropped a frame that was still in flight");
                }
            }

            let time = recording.time();
            let texture = self.pmfx.get_texture("main_colour").unwrap();
            let request = self.cmd_buf.read_back_texture(
                &self.swap_chain, texture, gfx::ResourceState::ShaderResource, &recording.buffers[bb])?;
            recording.pending[bb] = Some((request, time));
            recording.frame += 1;
        }
        Ok(())
    }

    /// Render and display a pmfx target 'blit_view_name' to the main window, draw imgui and swap buffers
    pub fn present(&mut self, blit_view_name: &str) {
        // execute pmfx command buffers first
        self.pmfx.execute(&mut self.device);

        // record the main view before any ui is drawn
        if let Err(err) = self.record_frame() {
            println!("hotline_rs::client: recording error: {}", err.msg);
            self.recording = None;
        }

        // main pass
        self.cmd_buf.transition_barrier(&gfx::TransitionBarrier {
            texture: Some(self.swap_chain.get_backbuffer_texture()),
            buffer: None,
            state_before: gfx::ResourceState::Present,
            state_after: gfx::ResourceState::RenderTarget,
        });

        // clear window
        self.cmd_buf.begin_render_pass(self.swap_chain.get_backbuffer_pass_mut());
        self.cmd_buf.end_render_pass();

        // blit
        self.cmd_buf.begin_render_pass(self.swap_chain.get_backbuffer_pass_no_clear());

        // get srv index of the pmfx target to blit to the window, if the target exists
        if let Some(tex) = self.pmfx.get_texture(blit_view_name) {
            // blit to main window
            let vp_rect = self.main_window.get_viewport_rect();
            self.cmd_buf.begin_event(0xff65cf82, "blit_pmfx");
            self.cmd_buf.set_viewport(&gfx::Viewport::from(vp_rect));
            self.cmd_buf.set_scissor_rect(&gfx::ScissorRect::from(vp_rect));
            let srv = tex.get_srv_index().unwrap();
            let fmt = self.swap_chain.get_backbuffer_pass_mut().get_format_hash();

            let pipeline = self.pmfx.get_render_pipeline_for_format("imdraw_blit", fmt).unwrap();
            // pmfx textures are allocated in the pmfx shader heap
            let heap = &self.pmfx.shader_heap;

            self.cmd_buf.set_render_pipeline(pipeline);
            self.cmd_buf.push_render_constants(pipeline, 0, 0, 2, 0, &[vp_rect.width as f32, vp_rect.height as f32]);

            // blit_texture is t1 in imdraw.hlsl
            self.cmd_buf.set_binding(pipeline, 1, 0, gfx::DescriptorType::ShaderResource, heap, srv);

            self.cmd_buf.set_index_buffer(&self.unit_quad_mesh.ib);
            self.cmd_buf.set_vertex_buffer(&self.unit_quad_mesh.vb, 0);
            self.cmd_buf.draw_indexed_instanced(6, 1, 0, 0, 0);
            self.cmd_buf.end_event();
        }

        let image_heaps = vec![
            &self.pmfx.shader_heap
        ];

        // render imgui, or only the foreground draw list (huds drawn over the main view) when it is hidden in fullscreen
        if !self.fullscreen {
            self.cmd_buf.begin_event(0xff1fb6c4, "imgui");

            self.imgui.render(
                &mut self.app,
                &mut self.main_window,
                &mut self.device,
                &mut self.cmd_buf,
                &image_heaps
            );

            self.cmd_buf.end_event();
        }
        else {
            self.cmd_buf.begin_event(0xff1fb6c4, "imgui_foreground");
            self.imgui.render_foreground(
                &mut self.app, &mut self.main_window, &mut self.device, &mut self.cmd_buf, &image_heaps);
            self.cmd_buf.end_event();
        }

        self.cmd_buf.end_render_pass();

        // transition to present
        self.cmd_buf.transition_barrier(&gfx::TransitionBarrier {
            texture: Some(self.swap_chain.get_backbuffer_texture()),
            buffer: None,
            state_before: gfx::ResourceState::RenderTarget,
            state_after: gfx::ResourceState::Present,
        });
        self.cmd_buf.close().unwrap();

        // execute the main window command buffer + swap
        self.device.execute(&self.cmd_buf);
        self.swap_chain.swap(&mut self.device);
    }

    /// Returns true if in fullscreen mode, where the main view is drawn straight to the window without the imgui ui
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    /// Enter or leave fullscreen mode, this can also be toggled with ctrl+shift+f
    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
    }

    /// Returns the screen space ((x, y), (width, height)) of the main view, which is the main dock content region or
    /// the whole window in fullscreen mode
    pub fn get_main_view_rect(&self) -> ((f32, f32), (f32, f32)) {
        if self.fullscreen {
            let pos = self.main_window.get_pos();
            let size = self.main_window.get_size();
            ((pos.x as f32, pos.y as f32), (size.x as f32, size.y as f32))
        }
        else {
            (self.imgui.get_main_dock_pos(), self.imgui.get_main_dock_size())
        }
    }

    /// Load a plugin `dylib` dynamically from the cargo package at `<path>/<name>`, `path` can be absolute or relative
    /// to the hotline directory, an empty path or "." is `hotline/plugins`. The plugin is rebuilt in its own cargo
    /// workspace when its source changes, so plugins can live outside of the hotline repository
    /// The lib can implement the `hotline_plugin!` and `Plugin` trait, but that is not required
    /// You can also just load libs and use `lib.get_symbol` to find custom callable code for other plugins.
    pub fn add_plugin_lib(&mut self, name: &str, path: &str) {
        if self.libs.contains_key(name) {
            println!("hotline_rs::client:: plugin already loaded: {}", name);
            return;
        }

        let hotline_path = PathBuf::from(super::get_data_path("../.."));

        let plugin_parent = if path.is_empty() || path == "." {
            hotline_path.join("plugins")
        }
        else if PathBuf::from(path).is_absolute() {
            PathBuf::from(path)
        }
        else {
            hotline_path.join(path)
        };
        let plugin_dir = plugin_parent.join(name);
        let manifest = plugin_dir.join("Cargo.toml");

        // forget plugins which no longer exist so they are not loaded from stale libs
        if !manifest.exists() {
            println!("hotline_rs::client:: plugin not found: {}", manifest.to_string_lossy());
            if let Some(plugin_info) = &mut self.user_config.plugins {
                plugin_info.remove(name);
            }
            return;
        }

        // find the cargo workspace the plugin is built in and where it outputs the lib
        let package = match plugin::get_cargo_package_info(&manifest, name) {
            Some(package) => package,
            None => {
                println!("hotline_rs::client:: failed to find cargo package for plugin: {}", manifest.to_string_lossy());
                return;
            }
        };

        // only dynamic libs can be loaded, crates which are linked statically into plugins are not plugins themselves
        if !package.is_dylib {
            println!("hotline_rs::client:: {} is not a dynamic lib, it cannot be loaded as a plugin", name);
            if let Some(plugin_info) = &mut self.user_config.plugins {
                plugin_info.remove(name);
            }
            return;
        }
        let workspace_root = package.workspace_root;
        let target_dir = package.target_dir;

        let lib_path = target_dir
            .join(crate::get_config_name())
            .to_str().unwrap().to_string();

        let src_path = plugin_dir.join("src");

        let plugin = PluginReloadResponder {
            name: name.to_string(),
            path: workspace_root.to_str().unwrap().to_string(),
            output_filepath: lib_path.to_string(),
            files: vec![
                src_path.join("lib.rs").to_str().unwrap().to_string()
            ],
            src_path: src_path.to_str().unwrap().to_string(),
        };

        #[cfg(target_os = "windows")]
        let lib_file = format!("{}.dll", name);
        #[cfg(target_os = "macos")]
        let lib_file = format!("lib{}.dylib", name);
        #[cfg(target_os = "linux")]
        let lib_file = format!("lib{}.so", name);

        if !std::path::Path::new(&lib_path).join(&lib_file).exists() {
            println!("hotline_rs::client:: plugin not found: {}/{}", lib_path, lib_file);
            return;
        }

        println!("hotline_rs::client:: loading plugin: {}/{}", lib_path, name);
        let lib = plugin::PluginLib::Dynamic(hot_lib_reloader::LibReloader::new(&lib_path, name, None).unwrap());
        unsafe {
            // create instance if it is a Plugin trait
            let create = lib.get_symbol::<unsafe extern "C" fn() -> *mut core::ffi::c_void>("create".as_bytes());

            let instance = if let Ok(create) = create {
                // create function returns pointer to instance
                create()
            }
            else {
                // allow null instances, in plugins which only export function calls and not plugin traits
                std::ptr::null_mut()
            };

            // keep hold of everything for updating
            self.plugins.push( PluginCollection {
                name: name.to_string(),
                instance,
                reloader: Some(Reloader::create(Box::new(plugin))),
                state: PluginState::Setup
            });
            self.libs.insert(name.to_string(), lib);
        }

        // Track the plugin for auto re-loading
        if self.user_config.plugins.is_none() {
            self.user_config.plugins = Some(HashMap::new());
        }

        // plugins inside the hotline repo are stored as "." so they are portable, others by absolute path
        let path = if plugin_parent == hotline_path.join("plugins") {
            ".".to_string()
        }
        else {
            plugin_parent.to_str().unwrap().replace('\\', "/")
        };

        if let Some(plugin_info) = &mut self.user_config.plugins {
            if plugin_info.contains_key(name) {
                plugin_info.remove(name);
            }
            plugin_info.insert(name.to_string(), PluginInfo { path });
        }
    }

    /// Adds a plugin crate which is linked statically into the binary instead of loaded from a dynamic lib. Its
    /// functions are found with `PluginLib::from_static`, it can't be hot reloaded and isn't saved to the user config
    pub fn add_plugin_static(&mut self, name: &str) {
        if self.libs.contains_key(name) {
            println!("hotline_rs::client:: plugin already loaded: {}", name);
            return;
        }
        let lib = plugin::PluginLib::from_static(name);
        if let plugin::PluginLib::Static(symbols) = &lib {
            println!("hotline_rs::client:: linked plugin: {} ({} symbols)", name, symbols.len());
        }
        unsafe {
            let instance = match lib.get_symbol::<unsafe extern "C" fn() -> *mut core::ffi::c_void>("create".as_bytes()) {
                Ok(create) => create(),
                Err(_) => std::ptr::null_mut()
            };
            self.plugins.push(PluginCollection {
                name: name.to_string(),
                instance,
                reloader: None,
                state: PluginState::Setup
            });
        }
        self.libs.insert(name.to_string(), lib);
    }

    /// Set the active demo in the "ecs" plugin data, restoring the demo's saved camera like selecting it in the ecs ui
    pub fn set_active_demo(&mut self, demo: &str) {
        let plugin_data = self.user_config.plugin_data.get_or_insert_with(Default::default);
        let ecs = plugin_data.entry("ecs".to_string()).or_insert_with(|| serde_json::json!({}));
        if let Some(ecs) = ecs.as_object_mut() {
            if ecs.get("active_demo").and_then(|d| d.as_str()) != Some(demo) {
                let camera = ["demo_cameras", "default_cameras"].iter()
                    .find_map(|cameras| ecs.get(*cameras).and_then(|c| c.get(demo)).cloned())
                    .unwrap_or(serde_json::Value::Null);
                ecs.insert("main_camera".to_string(), camera);
                ecs.insert("active_demo".to_string(), serde_json::Value::String(demo.to_string()));
            }
        }
    }

    /// Intenral core-ui function, it displays the main menu bar in the main window and
    /// A plugin menu which allows users to reload or unload live plugins.
    fn core_ui(&mut self) {
        // main menu bar
        if self.imgui.begin_main_menu_bar() {

            if self.imgui.begin_menu("File") {
                // allow us to add plugins from files (libs)
                if self.imgui.menu_item("Open") {
                    let file = A::open_file_dialog(os::OpenFileDialogFlags::FILES, vec![".toml"]);
                    if let Ok(file) = file {
                        if !file.is_empty() {
                            // add plugin from dll
                            let plugin_path = PathBuf::from(file[0].to_string());
                            let plugin_name = plugin_path.parent().unwrap().file_name().unwrap();
                            let plugin_path = plugin_path.parent().unwrap().parent().unwrap();
                            self.add_plugin_lib(plugin_name.to_str().unwrap(), plugin_path.to_str().unwrap());
                        }
                    }
                }

                // save configs for presets
                if self.imgui.menu_item("Save User Config") {
                    let folder = A::open_file_dialog(os::OpenFileDialogFlags::FOLDERS, Vec::new());
                    if let Ok(folder) = folder {
                        if !folder.is_empty() {
                            self.save_configs_to_location(&folder[0]);
                            self.imgui.save_ini_settings_to_location(&folder[0]);
                        }
                    }
                }

                self.imgui.separator();
                if self.imgui.menu_item("Exit") {
                    self.app.exit(0);
                }

                self.imgui.end_menu();
            }

            // menu per plugin to allow the user to unload or reload
            if self.imgui.begin_menu("Plugin") {
                for plugin in &mut self.plugins {
                    if self.imgui.begin_menu(&plugin.name) {
                        if self.imgui.menu_item("Reload") {
                            plugin.state = PluginState::Setup;
                        }
                        if self.imgui.menu_item("Unload") {
                            plugin.state = PluginState::Unload;
                        }
                        self.imgui.end_menu();
                    }
                }
                self.imgui.end_menu();
            }

            if self.imgui.begin_menu("View") {
                if self.imgui.menu_item("Fullscreen (Ctrl+Shift+F)") {
                    self.fullscreen = true;
                }
                let record_text = if self.is_recording() {
                    "Stop Recording (Ctrl+Shift+R)"
                }
                else {
                    "Record Video (Ctrl+Shift+R)"
                };
                if self.imgui.menu_item(record_text) {
                    self.toggle_recording();
                }
                self.imgui.end_menu();
            }

            if self.imgui.begin_menu("Time") {
                // pause dt
                let pause_text = if self.time.delta_paused {
                    "Resume Delta Time"
                }
                else {
                    "Pause Delta Time"
                };

                if self.imgui.menu_item(pause_text) {
                    self.time.delta_paused = !self.time.delta_paused;
                }

                // pause updates
                let pause_text = if self.time.paused {
                    "Resume Updates"
                }
                else {
                    "Pause Updates"
                };

                if self.imgui.menu_item(pause_text) {
                    self.time.paused = !self.time.paused;
                }

                // fixed time step
                if let Some(mut step) = self.time.fixed_delta {
                    let mut fixed = true;
                    if self.imgui.checkbox("##", &mut fixed) && !fixed {
                        self.time.fixed_delta = None;
                    }
                    self.imgui.same_line();
                    self.imgui.dummy(5.0, 0.0);
                    self.imgui.same_line();
                    if self.imgui.input_float("Fixed Timestep", &mut step) {
                        self.time.fixed_delta = Some(step)
                    }
                }
                else {
                    let mut fixed = false;
                    if self.imgui.checkbox("Fixed Timestep", &mut fixed) && fixed {
                        self.time.fixed_delta = Some(1.0 / 60.0);
                    }
                }

                // time scaling
                self.imgui.input_float("Time Scale", &mut self.time.time_scale);

                self.imgui.end_menu();
            }

            self.imgui.end_main_menu_bar();
        }
        // status bar
        if self.imgui.begin_window("status_bar") {
            // fps / cpu / gpu
            let fps = maths::round(1.0 / self.time.raw_delta) as u32;
            let cpu_ms = self.time.raw_delta * 1000.0;
            let gpu_ms = self.pmfx.get_total_stats().gpu_time_ms;
            self.imgui.text(
                &format!("fps: {} | cpu: {:.2}(ms) | gpu: {:.2}(ms)",
                fps, cpu_ms, gpu_ms
            ));
            self.imgui.same_line();

            // recording indicator
            if let Some(recording) = &self.recording {
                self.imgui.colour_text(&format!("| {} REC {:.1}s", font_awesome::strs::CIRCLE, recording.time()), vec4f(1.0, 0.0, 0.0, 1.0));
                self.imgui.same_line();
            }

            // hot reloading (plugins)
            let mut hot_name = String::from("");
            let mut col = vec4f(1.0, 1.0, 1.0, 1.0);
            for plugin in &self.plugins {
                if plugin.reloader.as_ref().is_some_and(|r| r.is_hot()) {
                    if !hot_name.is_empty() {
                        hot_name += " | "
                    }
                    hot_name = plugin.name.to_string();
                    col = vec4f(1.0, 0.0, 0.0, 1.0);
                }
            }

            // hot reloading (pmfx)
            if self.pmfx.reloader.is_hot() {
                if !hot_name.is_empty() {
                    hot_name += " | "
                }
                hot_name += "pmfx";
                col = vec4f(1.0, 0.0, 0.0, 1.0);
            }

            let hot_text = format!("{} {}", hot_name, font_awesome::strs::FIRE);
            self.imgui.right_align(self.imgui.calc_text_size(&hot_text).0 + 10.0);
            self.imgui.colour_text(&hot_text, col);
        }
        self.imgui.end();
    }

    /// Internal plugin yupdate function process reloads, setups and updates of hooked in plugins
    fn update_plugins(mut self) -> Self {
        // take the plugin mem so we can decouple the shared mutability between client and plugins
        let mut plugins = std::mem::take(&mut self.plugins);

        // call plugin ui functions
        for plugin in &mut plugins {
            let lib = self.libs.get(&plugin.name).expect("hotline::client: lib missing for plugin");
            unsafe {
                let ui = lib.get_symbol::<unsafe extern "C" fn(*mut Self, *mut core::ffi::c_void, *mut core::ffi::c_void)>("ui".as_bytes());
                if let Ok(ui_fn) = ui {
                    let imgui_ctx = self.imgui.get_current_context();
                    ui_fn(&mut self, plugin.instance, imgui_ctx);
                }
            }
        }

        // check for reloads
        let mut reload = false;
        for plugin in &mut plugins {
            let available = plugin.reloader.as_mut().is_some_and(|r| r.check_for_reload() == reloader::ReloadState::Available);
            if available || plugin.state == PluginState::Reload {
                    self.swap_chain.wait_for_last_frame();
                    reload = true;
                    plugin.state = PluginState::Reload;
                    break;
            }
        }

        // if we require a reload, we also re-setup all the other plugins
        // this could be configured to only re-setup necessary plugins that are dependent
        if reload {
            for plugin in &mut plugins {
                if plugin.state == PluginState::None {
                    plugin.state = PluginState::Setup
                }
            }
        }

        // perfrom unloads this will clean up memory, setup will be called again afterwards
        for plugin in &plugins {
            if plugin.state != PluginState::None {
                unsafe {
                    let lib = self.libs.get(&plugin.name).expect("hotline::client: lib missing for plugin");
                    let unload = lib.get_symbol::<unsafe extern "C" fn(*mut Self, PluginInstance, *mut core::ffi::c_void)>("unload".as_bytes());
                    if let Ok(unload_fn) = unload {
                        let imgui_ctx = self.imgui.get_current_context();
                        unload_fn(&mut self, plugin.instance, imgui_ctx);
                    }
                }
            }
        }

        // remove unloaded plugins entirely
        loop {
            let mut todo = false;
            for i in 0..plugins.len() {
                if plugins[i].state == PluginState::Unload {
                    if let Some(plugin_info) = &mut self.user_config.plugins {
                        plugin_info.remove_entry(&plugins[i].name);
                    }
                    self.libs.remove_entry(&plugins[i].name);
                    plugins.remove(i);
                    todo = true;
                    break;
                }
            }
            if !todo {
                break;
            }
        }

        // reload, actual reloading the lib of any libs which had changes
        for plugin in &mut plugins {
            if plugin.state == PluginState::Reload {
                // wait for lib reloader itself
                let lib = self.libs.get_mut(&plugin.name).expect("hotline::client: lib missing for plugin");
                let start = SystemTime::now();
                loop {
                    if lib.update().unwrap() {
                        break;
                    }
                    if start.elapsed().unwrap() > std::time::Duration::from_secs(10) {
                        println!("hotline::client: [warning] reloading plugin: {} timed out", plugin.name);
                        break;
                    }
                    std::hint::spin_loop();
                }

                // signal it's ok to continue
                if let Some(reloader) = &mut plugin.reloader {
                    reloader.complete_reload();
                }

                // create a new instance of the plugin
                unsafe {
                    let create = lib.get_symbol::<unsafe extern "C" fn() -> *mut core::ffi::c_void>("create".as_bytes());
                    if let Ok(create_fn) = create {
                        plugin.instance = create_fn();
                    }
                }
                // after reload, setup everything again
                plugin.state = PluginState::Setup;
            }
        }

        // setup
        for plugin in &plugins {
            let lib = self.libs.get(&plugin.name).expect("hotline::client: lib missing for plugin");
            unsafe {
                if plugin.state == PluginState::Setup {
                    let setup = lib.get_symbol::<unsafe extern "C" fn(*mut Self, *mut core::ffi::c_void, *mut core::ffi::c_void)>("setup".as_bytes());
                    if let Ok(setup_fn) = setup {
                        let imgui_ctx = self.imgui.get_current_context();
                        setup_fn(&mut self, plugin.instance, imgui_ctx);
                    }
                }
            }
        }

        // update
        if !self.time.paused {
            for plugin in &mut plugins {
                let lib = self.libs.get(&plugin.name).expect("hotline::client: lib missing for plugin");
                unsafe {
                    let update = lib.get_symbol::<unsafe extern "C" fn(*mut Self, *mut core::ffi::c_void, *mut core::ffi::c_void)>("update".as_bytes());
                    if let Ok(update_fn) = update {
                        let imgui_ctx = self.imgui.get_current_context();
                        update_fn(&mut self, plugin.instance, imgui_ctx);
                    }
                }
                plugin.state = PluginState::None;
            }
        }

        // move plugins back and return self
        self.plugins = plugins;
        self
    }

    /// Unloads all plugins and drops all mem
    fn unload(mut self) {
        let plugins = std::mem::take(&mut self.plugins);
        for plugin in &plugins {
            unsafe {
                let lib = self.libs.get(&plugin.name).expect("hotline::client: lib missing for plugin");
                let unload = lib.get_symbol::<unsafe extern "C" fn(*mut Self, PluginInstance, *mut core::ffi::c_void)>("unload".as_bytes());
                if let Ok(unload_fn) = unload {
                    let imgui_ctx = self.imgui.get_current_context();
                    unload_fn(&mut self, plugin.instance, imgui_ctx);
                }
            }
        }
    }

    /// Allows users to pass serializable data which is stored into the `UserConfig` for the app.
    /// Plugin data is arrange as a json object / dictionary hash map as so:
    /// "plugin_data": {
    ///     "plugin_name": {
    ///         "plugin_data_members": true
    ///     }
    ///     "another_plugin_name": {
    ///         "another_plugin_name_data": true
    ///     }
    /// }
    pub fn serialise_plugin_data<T: Serialize>(&mut self, plugin_name: &str, data: &T) {
        let serialised = serde_json::to_value(data).unwrap();
        if self.user_config.plugin_data.is_none() {
            self.user_config.plugin_data = Some(HashMap::new());
        }

        if let Some(plugin_data) = &mut self.user_config.plugin_data {
            *plugin_data.entry(plugin_name.to_string()).or_insert(serde_json::Value::default()) = serialised;
        }
    }

    /// Deserialises string json into a `T` returning defaults if the entry does not exist
    pub fn deserialise_plugin_data<T: Default + serde::de::DeserializeOwned>(&mut self, plugin_name: &str) -> T {
        // deserialise user data saved from a previous session
        if let Some(plugin_data) = &self.user_config.plugin_data {
            if plugin_data.contains_key(plugin_name) {
                serde_json::from_value(plugin_data[plugin_name].clone()).unwrap()
            }
            else {
                T::default()
            }
        }
        else {
            T::default()
        }
    }

    /// Very simple run loop which can take control of your application, you could roll your own
    pub fn run(mut self) -> Result<(), super::Error> {
        while self.app.run() {

            self.new_frame()?;

            // the client's own ui is for development, fullscreen leaves it out. Plugins still make their ui calls,
            // game huds drawn to the foreground draw list show in fullscreen
            if !self.fullscreen {
                self.core_ui();
                self.pmfx.show_ui(&mut self.imgui, true);
            }

            self = self.update_plugins();

            // the main view is shown in the main dock, or blitted straight to the window in fullscreen
            if !self.fullscreen {
                if let Some(tex) = self.pmfx.get_texture("main_colour") {
                    self.imgui.image_window("main_dock", tex);
                }
            }

            // record time before we do gpu stuff
            if let Ok(elapsed) = self.time.frame_start.elapsed() {
                self.time.update_delta = elapsed.as_secs_f32();
            }

            self.present(if self.fullscreen { "main_colour" } else { "" });

            // print d3d debug info messages to the console
            let info_queue = self.device.get_info_queue_messages()?;
            for msg in info_queue {
                println!("{}", msg);
            }

            // cleanup heaps
            self.pmfx.shader_heap.cleanup_dropped_resources(&self.swap_chain);
            self.device.cleanup_dropped_resources(&self.swap_chain);
        }

        // save out values for next time
        self.save_user_config();
        self.imgui.save_ini_settings();
        if self.is_recording() {
            self.toggle_recording();
        }
        self.swap_chain.wait_for_last_frame();

        // unloads plugins, dropping all gpu resources
        self.unload();

        Ok(())
    }

    /// Very simple run loop which can take control of your application, you could roll your own
    pub fn run_once(mut self) -> Result<(), super::Error> {
        for i in 0..3 {
            self.new_frame()?;

            self.core_ui();
            self.pmfx.show_ui(&mut self.imgui, true);

            self = self.update_plugins();

            if let Some(tex) = self.pmfx.get_texture("main_colour") {
                self.imgui.image_window("main_dock", tex);
            }

            // execute pmfx command buffers first
            self.pmfx.execute(&mut self.device);

            // main pass
            self.cmd_buf.transition_barrier(&gfx::TransitionBarrier {
                texture: Some(self.swap_chain.get_backbuffer_texture()),
                buffer: None,
                state_before: gfx::ResourceState::Present,
                state_after: gfx::ResourceState::RenderTarget,
            });

            // clear window
            self.cmd_buf.begin_render_pass(self.swap_chain.get_backbuffer_pass_mut());
            self.cmd_buf.end_render_pass();

            // blit
            self.cmd_buf.begin_render_pass(self.swap_chain.get_backbuffer_pass_no_clear());

            // render imgui
            self.cmd_buf.begin_event(0xff1fb6c4, "imgui");

            let image_heaps = vec![
                &self.pmfx.shader_heap
            ];

            self.imgui.render(
                &mut self.app,
                &mut self.main_window,
                &mut self.device,
                &mut self.cmd_buf,
                &image_heaps
            );

            self.cmd_buf.end_event();

            self.cmd_buf.end_render_pass();

            // transition to present
            self.cmd_buf.transition_barrier(&gfx::TransitionBarrier {
                texture: Some(self.swap_chain.get_backbuffer_texture()),
                buffer: None,
                state_before: gfx::ResourceState::RenderTarget,
                state_after: gfx::ResourceState::Present,
            });

            let readback_request = self.cmd_buf.read_back_backbuffer(&self.swap_chain)?;

            self.cmd_buf.close().unwrap();

            // execute the main window command buffer + swap
            self.device.execute(&self.cmd_buf);
            self.swap_chain.swap(&mut self.device);

            self.swap_chain.wait_for_last_frame();

            // wait for the second frame so the first one has data to read
            if i == 2 {
                let data = readback_request.map(&gfx::MapInfo {
                    subresource: 0,
                    read_start: 0,
                    read_end: usize::MAX
                })?;

                let output_dir = "target/test_output";
                if !std::path::PathBuf::from(output_dir.to_string()).exists() {
                    std::fs::create_dir(output_dir)?;
                }

                let output_filepath = format!("{}/{}.png", output_dir, &self.instance_name);
                image::write_to_file_from_gpu(&output_filepath, &data)?;

                readback_request.unmap();
            }

            // cleanup heaps
            self.pmfx.shader_heap.cleanup_dropped_resources(&self.swap_chain);
            self.device.cleanup_dropped_resources(&self.swap_chain);
        }

        self.swap_chain.wait_for_last_frame();

        // unloads plugins, dropping all gpu resources
        self.unload();

        Ok(())
    }
}