//! Full-window in-app PDF viewer overlay: page navigation, zoom, open
//! externally, and save as.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::{Align, CornerRadius, Frame, Layout, Margin, Rect, Sense, UiBuilder, Vec2, vec2};

use crate::app::App;
use crate::model::Action;
use crate::theme::{self, Icon};

const HEADER: f32 = 56.0;
const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 2.5;
const ZOOM_STEP: f32 = 0.25;
const BASE_RENDER_WIDTH: f32 = 1200.0;
const MAX_CACHED_PAGES: usize = 12;

enum PageState {
    Loading,
    Ready(egui::TextureHandle),
    Failed(String),
}

struct SharedPages {
    page_count: Option<u32>,
    pages: HashMap<(u32, u32), PageState>,
}

/// State of the currently open in-app PDF viewer.
pub struct PdfPreviewState {
    pub path: PathBuf,
    pub title: String,
    pub page: u32,
    pub zoom: f32,
    shared: Arc<Mutex<SharedPages>>,
}

impl PdfPreviewState {
    pub fn new(path: PathBuf, title: String) -> Self {
        Self {
            path,
            title,
            page: 0,
            zoom: 1.0,
            shared: Arc::new(Mutex::new(SharedPages {
                page_count: None,
                pages: HashMap::new(),
            })),
        }
    }

    pub fn page_count(&self) -> Option<u32> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .page_count
    }

    pub fn prev_page(&mut self) {
        self.page = self.page.saturating_sub(1);
    }

    pub fn next_page(&mut self) {
        if let Some(total) = self.page_count()
            && self.page + 1 < total
        {
            self.page += 1;
        }
    }

    pub fn zoom_in(&mut self) {
        self.zoom = (self.zoom + ZOOM_STEP).min(MAX_ZOOM);
    }

    pub fn zoom_out(&mut self) {
        self.zoom = (self.zoom - ZOOM_STEP).max(MIN_ZOOM);
    }

    pub fn reset_zoom(&mut self) {
        self.zoom = 1.0;
    }

    fn render_width(&self) -> u32 {
        ((BASE_RENDER_WIDTH * self.zoom).round() as u32).clamp(600, 3200)
    }

    fn current_page(&self, ctx: &egui::Context) -> PageRenderView {
        let width = self.render_width();
        let key = (self.page, width);
        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            match shared.pages.get(&key) {
                Some(PageState::Ready(handle)) => return PageRenderView::Ready(handle.clone()),
                Some(PageState::Failed(error)) => return PageRenderView::Failed(error.clone()),
                Some(PageState::Loading) => return PageRenderView::Loading,
                None => {
                    if shared.pages.len() >= MAX_CACHED_PAGES {
                        shared.pages.clear();
                    }
                    shared.pages.insert(key, PageState::Loading);
                }
            }
        }
        let shared = Arc::clone(&self.shared);
        let ctx_for_texture = ctx.clone();
        let page_index = self.page;
        let path = self.path.clone();
        crate::pdf::render_page_async(ctx.clone(), path, page_index, width, move |result| {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(rendered) => {
                    guard.page_count = Some(rendered.page_count);
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [rendered.width, rendered.height],
                        &rendered.rgba,
                    );
                    let handle = ctx_for_texture.load_texture(
                        format!("pdf-page-{page_index}-{width}"),
                        Arc::new(image),
                        egui::TextureOptions::LINEAR,
                    );
                    guard.pages.insert(key, PageState::Ready(handle));
                }
                Err(error) => {
                    guard.pages.insert(key, PageState::Failed(error));
                }
            }
        });
        PageRenderView::Loading
    }
}

enum PageRenderView {
    Loading,
    Ready(egui::TextureHandle),
    Failed(String),
}

pub(crate) fn modal_id() -> egui::Id {
    egui::Id::new("pdf-preview")
}

/// Draws the full-window PDF viewer overlay when open.
pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(mut preview) = app.pdf_preview.take() else {
        return;
    };
    let palette = app.palette;
    let locale = app.locale;
    let mut actions: Vec<Action> = Vec::new();
    let mut backdrop_clicked = false;

    let screen = ctx.content_rect();
    let area = egui::Area::new(modal_id())
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min);
    let response = egui::Modal::new(modal_id())
        .area(area)
        .frame(Frame::new().fill(palette.overlay))
        .backdrop_color(palette.shadow)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            let window = Rect::from_min_size(screen.min, screen.size());
            ui.painter().rect_filled(window, 0.0, palette.overlay);
            let (_, backdrop) = ui.allocate_exact_size(window.size(), Sense::CLICK);

            let header_rect = Rect::from_min_size(window.min, vec2(window.width(), HEADER));
            let stage = Rect::from_min_max(egui::pos2(window.min.x, header_rect.max.y), window.max);

            super::caption_drag(ui, header_rect);
            let room = super::caption_room(ui.ctx(), header_rect, 0.0);
            let inset = header_rect.shrink2(vec2(14.0, 0.0));
            let inset = Rect::from_min_max(
                inset.min + vec2(room.left, 0.0),
                inset.max - vec2(room.right, 0.0),
            );
            let mut head = ui.new_child(UiBuilder::new().max_rect(inset));
            head.set_clip_rect(header_rect);
            header(&mut head, &palette, locale, &mut preview, &mut actions);

            let mut body = ui.new_child(UiBuilder::new().max_rect(stage));
            body.set_clip_rect(stage);
            draw_stage(
                &mut body,
                &palette,
                locale,
                &mut preview,
                stage,
                &mut actions,
            );

            backdrop_clicked = backdrop.clicked();
        });

    if response.should_close() || backdrop_clicked {
        actions.push(Action::ClosePdfPreview);
    }
    app.pdf_preview = Some(preview);
    app.actions.extend(actions);
}

fn header(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    locale: crate::i18n::Locale,
    preview: &mut PdfPreviewState,
    actions: &mut Vec<Action>,
) {
    ui.horizontal_centered(|ui| {
        theme::icon(ui, Icon::FileText, 18.0, palette.accent);
        ui.add_space(6.0);
        theme::text(ui, &preview.title, theme::bold(14.5), palette.text);
        if let Some(total) = preview.page_count() {
            ui.add_space(10.0);
            let counter = format!("{} / {total}", preview.page + 1);
            theme::text(ui, &counter, theme::regular(13.0), palette.secondary);
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button(
                ui,
                Icon::X,
                18.0,
                palette.secondary,
                palette.text,
                &crate::i18n::gettext(locale, "Close"),
            )
            .clicked()
            {
                actions.push(Action::ClosePdfPreview);
            }
            ui.add_space(4.0);
            if theme::icon_button(
                ui,
                Icon::Download,
                18.0,
                palette.secondary,
                palette.text,
                &crate::i18n::gettext(locale, "Save as…"),
            )
            .clicked()
            {
                actions.push(Action::SaveAttachmentAs {
                    path: preview.path.clone(),
                    name: preview.title.clone(),
                });
            }
            if theme::icon_button(
                ui,
                Icon::ExternalLink,
                18.0,
                palette.secondary,
                palette.text,
                &crate::i18n::gettext(locale, "Open externally"),
            )
            .clicked()
            {
                actions.push(Action::OpenFile(preview.path.clone()));
            }
            ui.add_space(10.0);

            if theme::icon_button(
                ui,
                Icon::Plus,
                16.0,
                palette.secondary,
                palette.text,
                &crate::i18n::gettext(locale, "Zoom in"),
            )
            .clicked()
            {
                preview.zoom_in();
            }
            let zoom_label = format!("{}%", (preview.zoom * 100.0).round() as u32);
            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new(zoom_label)
                            .font(theme::regular(12.5))
                            .color(palette.text),
                    )
                    .frame(false),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                preview.reset_zoom();
            }
            if theme::icon_button(
                ui,
                Icon::Minus,
                16.0,
                palette.secondary,
                palette.text,
                &crate::i18n::gettext(locale, "Zoom out"),
            )
            .clicked()
            {
                preview.zoom_out();
            }

            if let Some(total) = preview.page_count()
                && total > 1
            {
                ui.add_space(10.0);
                let has_next = preview.page + 1 < total;
                ui.add_enabled_ui(has_next, |ui| {
                    if theme::icon_button(
                        ui,
                        Icon::ChevronRight,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &crate::i18n::gettext(locale, "Next page"),
                    )
                    .clicked()
                    {
                        preview.next_page();
                    }
                });
                let has_prev = preview.page > 0;
                ui.add_enabled_ui(has_prev, |ui| {
                    if theme::icon_button(
                        ui,
                        Icon::ChevronLeft,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &crate::i18n::gettext(locale, "Previous page"),
                    )
                    .clicked()
                    {
                        preview.prev_page();
                    }
                });
            }
        });
    });
}

fn draw_stage(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    locale: crate::i18n::Locale,
    preview: &mut PdfPreviewState,
    stage: Rect,
    actions: &mut Vec<Action>,
) {
    match preview.current_page(ui.ctx()) {
        PageRenderView::Loading => {
            ui.put(
                Rect::from_center_size(stage.center(), Vec2::splat(28.0)),
                egui::Spinner::new(),
            );
        }
        PageRenderView::Failed(error) => {
            let center = Rect::from_center_size(stage.center(), vec2(360.0, 140.0));
            ui.scope_builder(
                UiBuilder::new()
                    .max_rect(center)
                    .layout(Layout::top_down(Align::Center)),
                |ui| {
                    theme::text(ui, &error, theme::regular(13.5), palette.secondary);
                    ui.add_space(12.0);
                    if theme::pill_button(
                        ui,
                        palette,
                        &crate::i18n::gettext(locale, "Open externally"),
                        true,
                    )
                    .clicked()
                    {
                        actions.push(Action::OpenFile(preview.path.clone()));
                    }
                },
            );
        }
        PageRenderView::Ready(handle) => {
            let tex_size = handle.size_vec2();
            let avail = (stage.size() - vec2(48.0, 32.0)).max(Vec2::splat(100.0));
            let fit_scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).min(1.0);
            let display_size = tex_size * fit_scale * preview.zoom;
            egui::ScrollArea::both()
                .id_salt(("pdf-stage-scroll", preview.page))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(16.0);
                        Frame::new()
                            .fill(egui::Color32::WHITE)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::ZERO)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Image::from_texture(&handle)
                                        .fit_to_exact_size(display_size),
                                );
                            });
                        ui.add_space(16.0);
                    });
                });
        }
    }
}
