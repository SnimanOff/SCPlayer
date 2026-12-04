use crate::app::App;
use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
use std::{error::Error, num::NonZeroU32, rc::Rc, time::Instant};
use tokio::runtime::Handle;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    window::{Window, WindowId},
};

type UiResult<T> = Result<T, Box<dyn Error>>;

pub fn run(viewport: egui::ViewportBuilder, runtime: Handle) -> UiResult<()> {
    let event_loop = EventLoop::<Instant>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let ctx = egui::Context::default();
    ctx.set_request_repaint_callback(move |request| {
        if let Some(when) = Instant::now().checked_add(request.delay) {
            let _ = proxy.send_event(when);
        }
    });
    let mut desktop = Desktop {
        app: App::new(&ctx, runtime)?,
        ctx,
        viewport,
        screen: None,
        display: softbuffer::Context::new(event_loop.owned_display_handle())?,
        repaint_at: None,
        error: None,
    };
    event_loop.run_app(&mut desktop)?;
    desktop.error.map_or(Ok(()), Err)
}

struct Desktop {
    app: App,
    ctx: egui::Context,
    viewport: egui::ViewportBuilder,
    screen: Option<Screen>,
    display: softbuffer::Context<OwnedDisplayHandle>,
    repaint_at: Option<Instant>,
    error: Option<Box<dyn Error>>,
}

struct Screen {
    window: Rc<Window>,
    input: egui_winit::State,
    surface: softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>,
    painter: EguiSoftwareRender,
}

impl Desktop {
    fn open_window(&self, events: &ActiveEventLoop) -> UiResult<Screen> {
        let window = Rc::new(egui_winit::create_window(
            &self.ctx,
            events,
            &self.viewport,
        )?);
        let input = egui_winit::State::new(
            self.ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        let surface = softbuffer::Surface::new(&self.display, window.clone())?;
        window.request_redraw();
        Ok(Screen {
            window,
            input,
            surface,
            // Draw into the window's pixel buffer directly. The player has a single small view.
            painter: EguiSoftwareRender::new(ColorFieldOrder::Bgra).with_caching(false),
        })
    }
}

impl Screen {
    fn draw(&mut self, ctx: &egui::Context, app: &mut App) -> UiResult<()> {
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        let mut input = self.input.take_egui_input(&self.window);
        egui_winit::update_viewport_info(
            input.viewports.entry(egui::ViewportId::ROOT).or_default(),
            ctx,
            &self.window,
            false,
        );
        let frame = ctx.run(input, |ctx| app.render(ctx));
        self.input
            .handle_platform_output(&self.window, frame.platform_output);
        self.surface.resize(w, h)?;
        let mut pixels = self.surface.buffer_mut()?;
        pixels.fill(0);
        let mut target = BufferMutRef::new(
            bytemuck::cast_slice_mut(&mut pixels),
            w.get() as usize,
            h.get() as usize,
        );
        let meshes = ctx.tessellate(frame.shapes, frame.pixels_per_point);
        self.painter.render(
            &mut target,
            &meshes,
            &frame.textures_delta,
            frame.pixels_per_point,
        );
        pixels.present()?;
        Ok(())
    }
}

impl ApplicationHandler<Instant> for Desktop {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.screen.is_none() {
            match self.open_window(events) {
                Ok(screen) => self.screen = Some(screen),
                Err(error) => {
                    self.error = Some(error);
                    events.exit();
                }
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(screen) = &mut self.screen else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => events.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(error) = screen.draw(&self.ctx, &mut self.app) {
                    self.error = Some(error);
                    events.exit();
                }
            }
            event => {
                if screen.input.on_window_event(&screen.window, &event).repaint {
                    screen.window.request_redraw();
                }
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, when: Instant) {
        self.repaint_at = Some(self.repaint_at.map_or(when, |previous| previous.min(when)));
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        if let Some(when) = self.repaint_at {
            if when > Instant::now() {
                events.set_control_flow(ControlFlow::WaitUntil(when));
                return;
            }
            self.repaint_at = None;
            if let Some(screen) = &self.screen {
                screen.window.request_redraw();
            }
        }
        events.set_control_flow(ControlFlow::Wait);
    }
}
