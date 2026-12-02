use gpui::Pixels;
use settings::{IntoGpui, RegisterSetting, Settings};
use workspace::dock::DockPosition;

#[derive(Debug, RegisterSetting)]
pub struct CollaborationPanelSettings {
    pub button: bool,
    pub dock: DockPosition,
    pub default_width: Pixels,
}

impl Settings for CollaborationPanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.collaboration_panel.as_ref();

        Self {
            button: panel.and_then(|p| p.button).unwrap_or(true),
            dock: panel
                .and_then(|p| p.dock)
                .map(Into::into)
                .unwrap_or(DockPosition::Right),
            default_width: panel
                .and_then(|p| p.default_width)
                .map(IntoGpui::into_gpui)
                .unwrap_or(gpui::px(240.0)),
        }
    }
}
