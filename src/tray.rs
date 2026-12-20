use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayColor {
    Off,
    Ok,
    Warn,
    Error,
}

impl TrayColor {
    fn rgb(self) -> (u8, u8, u8) {
        match self {
            TrayColor::Off => (100, 116, 139),   // #64748B Slate
            TrayColor::Ok => (16, 185, 129),     // #10B981 Green
            TrayColor::Warn => (245, 158, 11),   // #F59E0B Amber
            TrayColor::Error => (239, 68, 68),   // #EF4444 Red
        }
    }
}

pub fn make_clock_rgba(color: TrayColor, size: u32) -> Vec<u8> {
    let (cr, cg, cb) = color.rgb();
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let center = (size as f32 - 1.0) / 2.0;
    let r_outer = size as f32 * 0.46;
    let r_border = size as f32 * 0.40;
    let r_inner = size as f32 * 0.28;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * size + x) * 4) as usize;

            if dist <= r_inner {
                // White clock face
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else if dist <= r_border {
                // Status ring
                rgba[idx] = cr;
                rgba[idx + 1] = cg;
                rgba[idx + 2] = cb;
                rgba[idx + 3] = 255;
            } else if dist <= r_outer {
                // Dark border
                rgba[idx] = 30;
                rgba[idx + 1] = 41;
                rgba[idx + 2] = 59;
                rgba[idx + 3] = 255;
            }
        }
    }

    // Draw clock hands (12 o'clock and ~4 o'clock)
    let draw_pixel = |buf: &mut [u8], px: i32, py: i32| {
        if px >= 0 && py >= 0 && (px as u32) < size && (py as u32) < size {
            let idx = ((py as u32 * size + px as u32) * 4) as usize;
            buf[idx] = 15;
            buf[idx + 1] = 23;
            buf[idx + 2] = 42;
            buf[idx + 3] = 255;
        }
    };

    let cx = center.round() as i32;
    let cy = center.round() as i32;
    let arm_len = (size as f32 * 0.22) as i32;
    for d in 0..=arm_len {
        draw_pixel(&mut rgba, cx, cy - d);
        draw_pixel(&mut rgba, cx + 1, cy - d);
    }
    for d in 0..=((arm_len * 3) / 4) {
        draw_pixel(&mut rgba, cx + d, cy + d / 2);
        draw_pixel(&mut rgba, cx + d, cy + d / 2 + 1);
    }

    rgba
}

pub fn make_tray_icon(color: TrayColor) -> Icon {
    let size = 32;
    let rgba = make_clock_rgba(color, size);
    Icon::from_rgba(rgba, size, size).expect("valid tray icon rgba")
}

pub struct TrayController {
    pub tray: TrayIcon,
    pub item_status: MenuItem,
    pub item_auto: CheckMenuItem,
    pub id_open: MenuId,
    pub id_measure: MenuId,
    pub id_sync: MenuId,
    pub id_auto: MenuId,
    pub id_quit: MenuId,
}

impl TrayController {
    pub fn new(auto_enabled: bool) -> Result<Self, String> {
        let menu = Menu::new();
        let item_status = MenuItem::new("상태: 대기 중", false, None);
        let item_open = MenuItem::new("대시보드 / 설정 열기", true, None);
        let item_measure = MenuItem::new("지금 측정 (Dry-Run)", true, None);
        let item_sync = MenuItem::new("지금 즉시 동기화", true, None);
        let item_auto = CheckMenuItem::new("자동 동기화 활성화", true, auto_enabled, None);
        let item_quit = MenuItem::new("종료", true, None);

        let id_open = item_open.id().clone();
        let id_measure = item_measure.id().clone();
        let id_sync = item_sync.id().clone();
        let id_auto = item_auto.id().clone();
        let id_quit = item_quit.id().clone();

        menu.append(&item_status).map_err(|e| e.to_string())?;
        menu.append(&PredefinedMenuItem::separator()).map_err(|e| e.to_string())?;
        menu.append(&item_open).map_err(|e| e.to_string())?;
        menu.append(&item_measure).map_err(|e| e.to_string())?;
        menu.append(&item_sync).map_err(|e| e.to_string())?;
        menu.append(&item_auto).map_err(|e| e.to_string())?;
        menu.append(&PredefinedMenuItem::separator()).map_err(|e| e.to_string())?;
        menu.append(&item_quit).map_err(|e| e.to_string())?;

        let init_color = if auto_enabled { TrayColor::Ok } else { TrayColor::Off };
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("T-Sync-Rust | 자동 동기화 꺼짐 (수동 모드)")
            .with_icon(make_tray_icon(init_color))
            .build()
            .map_err(|e| format!("트레이 아이콘 생성 실패: {e}"))?;

        Ok(Self {
            tray,
            item_status,
            item_auto,
            id_open,
            id_measure,
            id_sync,
            id_auto,
            id_quit,
        })
    }

    pub fn update(&self, color: TrayColor, tooltip: &str, status_text: &str, auto_enabled: bool) {
        let _ = self.tray.set_icon(Some(make_tray_icon(color)));
        let _ = self.tray.set_tooltip(Some(tooltip));
        self.item_status.set_text(status_text);
        self.item_auto.set_checked(auto_enabled);
    }
}
