pub mod layout;
pub mod segment;

use std::rc::Rc;

use tracing::info;
use windows::core::Result;

use crate::config::AuraConfig;
use crate::render::RenderContext;
use crate::taskbar::layout::{compute_monitor_layout, MonitorLayout, SegmentKind};
use crate::taskbar::segment::SegmentWindow;
use crate::win32::monitor::{enumerate_monitors, MonitorInfo};

pub const STAGE1_LEFT_WIDTH_DIP: f32 = 140.0;
pub const STAGE1_PRIMARY_CENTER_WIDTH_DIP: f32 = 320.0;
pub const STAGE1_SECONDARY_CENTER_WIDTH_DIP: f32 = 220.0;
pub const STAGE1_RIGHT_WIDTH_DIP: f32 = 210.0;

pub fn stage1_desired_widths(is_primary: bool) -> (f32, f32, f32) {
    let center = if is_primary {
        STAGE1_PRIMARY_CENTER_WIDTH_DIP
    } else {
        STAGE1_SECONDARY_CENTER_WIDTH_DIP
    };
    (STAGE1_LEFT_WIDTH_DIP, center, STAGE1_RIGHT_WIDTH_DIP)
}

pub struct MonitorTaskbar {
    monitor: MonitorInfo,
    layout: MonitorLayout,
    left: Option<SegmentWindow>,
    center: SegmentWindow,
    right: SegmentWindow,
}

impl MonitorTaskbar {
    fn create(
        monitor: MonitorInfo,
        config: &AuraConfig,
        render_ctx: &Rc<RenderContext>,
    ) -> Result<Self> {
        let (left_w, center_w, right_w) = stage1_desired_widths(monitor.is_primary);
        let layout = compute_monitor_layout(&monitor, &config.taskbar, left_w, center_w, right_w);

        let left = match layout.left {
            Some(rect) => Some(SegmentWindow::create(
                SegmentKind::Left,
                rect,
                monitor.dpi_x,
                "AuraBar • Left".to_string(),
                config.appearance.clone(),
                config.taskbar.size_preset,
                Rc::clone(render_ctx),
            )?),
            None => None,
        };

        let center_label = if monitor.is_primary {
            "AuraBar • Center".to_string()
        } else {
            "AuraBar".to_string()
        };
        let center = SegmentWindow::create(
            SegmentKind::Center,
            layout.center,
            monitor.dpi_x,
            center_label,
            config.appearance.clone(),
            config.taskbar.size_preset,
            Rc::clone(render_ctx),
        )?;

        let right = SegmentWindow::create(
            SegmentKind::Right,
            layout.right,
            monitor.dpi_x,
            "AuraBar • System".to_string(),
            config.appearance.clone(),
            config.taskbar.size_preset,
            Rc::clone(render_ctx),
        )?;

        Ok(Self {
            monitor,
            layout,
            left,
            center,
            right,
        })
    }

    fn apply_config(&mut self, config: &AuraConfig, render_ctx: &Rc<RenderContext>) {
        let (left_w, center_w, right_w) = stage1_desired_widths(self.monitor.is_primary);
        self.layout =
            compute_monitor_layout(&self.monitor, &config.taskbar, left_w, center_w, right_w);

        match (layout_has_left(&self.layout), &mut self.left) {
            (Some(rect), Some(win)) => {
                win.set_rect(rect, self.monitor.dpi_x);
                win.update_style(&config.appearance, config.taskbar.size_preset);
            }
            (Some(rect), None) => {
                if let Ok(win) = SegmentWindow::create(
                    SegmentKind::Left,
                    rect,
                    self.monitor.dpi_x,
                    "AuraBar • Left".to_string(),
                    config.appearance.clone(),
                    config.taskbar.size_preset,
                    Rc::clone(render_ctx),
                ) {
                    self.left = Some(win);
                }
            }
            (None, slot @ Some(_)) => {
                *slot = None;
            }
            (None, None) => {}
        }

        self.center
            .set_rect(self.layout.center, self.monitor.dpi_x);
        self.center
            .update_style(&config.appearance, config.taskbar.size_preset);

        self.right.set_rect(self.layout.right, self.monitor.dpi_x);
        self.right
            .update_style(&config.appearance, config.taskbar.size_preset);
    }

    fn assert_topmost(&self) {
        if let Some(left) = &self.left {
            left.assert_topmost();
        }
        self.center.assert_topmost();
        self.right.assert_topmost();
    }
}

fn layout_has_left(layout: &MonitorLayout) -> Option<crate::win32::monitor::RectPx> {
    layout.left
}

/// Manages one floating segment set per connected display monitor.
pub struct TaskbarManager {
    render_ctx: Rc<RenderContext>,
    monitors: Vec<MonitorTaskbar>,
    config: AuraConfig,
}

impl TaskbarManager {
    pub fn new(render_ctx: Rc<RenderContext>, config: AuraConfig) -> Result<Self> {
        let mut mgr = Self {
            render_ctx,
            monitors: Vec::new(),
            config,
        };
        mgr.rebuild_for_monitors()?;
        Ok(mgr)
    }

    pub fn rebuild_for_monitors(&mut self) -> Result<()> {
        // Destroy existing segment windows before creating updated ones.
        self.monitors.clear();

        let detected = enumerate_monitors();
        info!(count = detected.len(), "Building taskbar segments for monitors");

        for mon in detected {
            let tb = MonitorTaskbar::create(mon, &self.config, &self.render_ctx)?;
            self.monitors.push(tb);
        }
        Ok(())
    }

    pub fn apply_config(&mut self, config: AuraConfig) {
        self.config = config;
        for tb in &mut self.monitors {
            tb.apply_config(&self.config, &self.render_ctx);
        }
    }

    pub fn assert_topmost(&self) {
        for tb in &self.monitors {
            tb.assert_topmost();
        }
    }
}
