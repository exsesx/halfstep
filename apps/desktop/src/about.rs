//! The About tab of Settings: the version to quote in a report, where Halfstep
//! keeps its data, and the bundled open-source notices.

use std::path::{Path, PathBuf};

use gpui_kit::component::{Sizable, button::Button};
use gpui_kit::{AnyElement, App, prelude::*};

use crate::{
    appearance::UiMetrics,
    ui_kit::{copy_text_button, setting_row, settings_section},
};

/// The commit a packaged build was made from, stamped by the packaging script.
const COMMIT: Option<&str> = option_env!("HALFSTEP_COMMIT");

/// What the About tab shows, read once when Settings is created.
pub(crate) struct AboutInfo {
    /// The version and commit, such as `0.2.0 (b889a7e)`.
    version: String,
    /// The plain text the Copy button copies.
    report: String,
    data_dir: Option<PathBuf>,
    notices: Option<PathBuf>,
}

impl AboutInfo {
    /// This build's version, the running Mac, and `data_dir`, the folder that
    /// holds the settings file.
    pub(crate) fn current(data_dir: Option<PathBuf>) -> Self {
        let version = full_version(env!("CARGO_PKG_VERSION"), COMMIT);
        let report = version_report(
            &version,
            &halfstep_macos::system_version().to_string(),
            halfstep_macos::architecture(),
        );
        let notices = std::env::current_exe()
            .ok()
            .and_then(|executable| bundled_notices(&executable));

        Self {
            version,
            report,
            data_dir,
            notices,
        }
    }
}

/// `version`, followed by the commit in parentheses when one is known.
fn full_version(version: &str, commit: Option<&str>) -> String {
    match commit.filter(|commit| !commit.is_empty()) {
        Some(commit) => format!("{version} ({commit})"),
        None => version.to_owned(),
    }
}

/// The copied version text: one line each for Halfstep, macOS and the processor.
fn version_report(version: &str, system: &str, architecture: &str) -> String {
    format!("Halfstep {version}\n{system}\n{architecture}")
}

/// The notices file inside the app bundle that holds `executable`, when it
/// exists. A development build runs outside a bundle and has none.
fn bundled_notices(executable: &Path) -> Option<PathBuf> {
    let contents = executable.parent()?.parent()?;
    let notices = contents.join("Resources/THIRD_PARTY_NOTICES.md");

    notices.is_file().then_some(notices)
}

/// The About tab's sections.
pub(crate) fn about_sections(info: &AboutInfo, cx: &App) -> Vec<AnyElement> {
    let metrics = UiMetrics::read(cx);
    let action = |id: &'static str, label: &'static str, path: PathBuf, open: fn(&App, &Path)| {
        Button::new(id)
            .outline()
            .with_size(metrics.control_size())
            .label(label)
            .on_click(move |_, _, cx| open(cx, &path))
            .into_any_element()
    };
    let show_data = info
        .data_dir
        .clone()
        .map(|dir| action("show-data-folder", "Show in Finder", dir, App::reveal_path));
    let acknowledgements = info.notices.clone().map(|notices| {
        settings_section(
            "Acknowledgements",
            [setting_row(
                "Open-source software",
                "Halfstep is built on open-source libraries.",
                Some(action(
                    "show-notices",
                    "Show",
                    notices,
                    App::open_with_system,
                )),
                cx,
            )
            .debug_selector(|| "about-acknowledgements-row".to_owned())],
            cx,
        )
    });

    let mut sections = vec![
        settings_section(
            "Halfstep",
            [setting_row(
                "Version",
                info.version.clone(),
                Some(copy_text_button("copy-version", info.report.clone()).into_any_element()),
                cx,
            )
            .debug_selector(|| "about-version-row".to_owned())],
            cx,
        ),
        settings_section(
            "Your Data",
            [setting_row(
                "Stored on this Mac",
                "Conversations, settings and model lists stay in one folder on this Mac. Settings save automatically.",
                show_data,
                cx,
            )
            .debug_selector(|| "about-data-row".to_owned())],
            cx,
        ),
    ];
    sections.extend(acknowledgements);

    sections
}

#[cfg(test)]
mod tests {
    use super::{bundled_notices, full_version, version_report};

    #[test]
    fn the_version_names_the_commit_only_when_one_is_known() {
        assert_eq!(full_version("0.2.0", Some("b889a7e")), "0.2.0 (b889a7e)");
        assert_eq!(
            full_version("0.2.0", Some("b889a7e-dirty")),
            "0.2.0 (b889a7e-dirty)"
        );

        assert_eq!(full_version("0.2.0", None), "0.2.0");
        assert_eq!(full_version("0.2.0", Some("")), "0.2.0");
    }

    #[test]
    fn the_copied_report_has_one_line_per_fact() {
        let with_commit = version_report(
            &full_version("0.2.0", Some("b889a7e")),
            "macOS 26.2 (25C56)",
            "Apple Silicon",
        );
        let without_commit = version_report(
            &full_version("0.2.0", None),
            "macOS 15.7.1",
            "Apple Silicon",
        );

        assert_eq!(
            with_commit,
            "Halfstep 0.2.0 (b889a7e)\nmacOS 26.2 (25C56)\nApple Silicon"
        );
        assert_eq!(
            without_commit,
            "Halfstep 0.2.0\nmacOS 15.7.1\nApple Silicon"
        );
    }

    #[test]
    fn notices_are_found_only_inside_a_bundle_that_has_them() {
        let root = std::env::temp_dir().join(format!(
            "halfstep-about-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now(),
        ));
        let contents = root.join("Halfstep.app/Contents");
        let executable = contents.join("MacOS/halfstep");
        std::fs::create_dir_all(contents.join("Resources")).expect("bundle folders");

        assert_eq!(bundled_notices(&executable), None);

        let notices = contents.join("Resources/THIRD_PARTY_NOTICES.md");
        std::fs::write(&notices, "notices").expect("notices file");

        assert_eq!(bundled_notices(&executable), Some(notices));

        std::fs::remove_dir_all(root).expect("remove the temporary bundle");
    }
}

#[cfg(test)]
mod layout_tests {
    use std::path::PathBuf;

    use super::{AboutInfo, about_sections};
    use crate::appearance::UiMetrics;
    use gpui_kit::component::v_flex;
    use gpui_kit::{
        AppContext, Bounds, Context, Point, Render, TestAppContext, VisualTestContext, Window,
        WindowBounds, WindowOptions, prelude::*, px, size,
    };

    const WIDTH: f32 = 380.;

    struct AboutHarness {
        notices: Option<PathBuf>,
    }

    impl Render for AboutHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let info = AboutInfo {
                version: "0.2.0 (b889a7e)".to_owned(),
                report: "Halfstep 0.2.0 (b889a7e)\nmacOS 26.2 (25C56)\nApple Silicon".to_owned(),
                data_dir: Some(PathBuf::from("/nonexistent/Halfstep")),
                notices: self.notices.clone(),
            };

            v_flex()
                .size_full()
                .px(px(20.))
                .children(about_sections(&info, cx))
        }
    }

    fn draw(notices: Option<PathBuf>, cx: &mut TestAppContext) -> VisualTestContext {
        let (window, _) = cx
            .update(|cx| {
                cx.set_global(UiMetrics::default());
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds {
                            origin: Point::default(),
                            size: size(px(WIDTH), px(600.)),
                        })),
                        ..Default::default()
                    },
                    cx,
                    move |_, cx| cx.new(|_| AboutHarness { notices }),
                )
            })
            .expect("open about layout fixture");
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx
    }

    #[gpui::test]
    fn acknowledgements_show_only_with_a_notices_file(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        let mut without = draw(None, cx);

        assert!(without.debug_bounds("about-version-row").is_some());
        assert!(without.debug_bounds("about-data-row").is_some());
        assert!(without.debug_bounds("about-acknowledgements-row").is_none());

        let mut with = draw(Some(PathBuf::from("/nonexistent/NOTICES.md")), cx);

        assert!(with.debug_bounds("about-acknowledgements-row").is_some());
    }

    #[gpui::test]
    fn about_rows_keep_to_the_panel(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut cx = draw(Some(PathBuf::from("/nonexistent/NOTICES.md")), cx);

        for selector in [
            "about-version-row",
            "about-data-row",
            "about-acknowledgements-row",
        ] {
            let row = cx.debug_bounds(selector).expect("row laid out");

            assert!(
                row.right() <= px(WIDTH - 20.) + px(0.5),
                "{selector} keeps to the panel: {row:?}"
            );
        }
    }
}
