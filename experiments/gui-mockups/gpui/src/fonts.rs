//! Embedded OFL fonts copied from `common/fonts/` at compile time.

use std::borrow::Cow;

pub fn load(cx: &mut gpui::App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../../common/fonts/NotoSans-Variable.ttf")),
        Cow::Borrowed(include_bytes!("../../common/fonts/Montserrat-Variable.ttf")),
        Cow::Borrowed(include_bytes!("../../common/fonts/IBMPlexMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../../common/fonts/IBMPlexMono-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../../common/fonts/Roboto-Variable.ttf")),
        Cow::Borrowed(include_bytes!(
            "../../common/fonts/RobotoCondensed-Variable.ttf"
        )),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        eprintln!("failed to register fonts: {error:#}");
    }
}
