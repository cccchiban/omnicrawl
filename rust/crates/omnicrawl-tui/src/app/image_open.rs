//! 会话里的图片：点击时交给系统默认应用打开。
//!
//! 终端里能看到的一切图片都只是半块字形缩略图（[`crate::ui::image_preview`]），像素级细节
//! 在那几行字符格里根本放不下。这里因此不自己实现查看器，只做两件事：
//!
//! 1. 把附件**原文**写进工作区临时目录（[`crate::image_archive::images_directory`]，
//!    与粘贴归档同一落点）——缩略图的源图是降到 640px 的中间结果，拿它去打开等于给用户一张糊图；
//! 2. 交给系统注册的默认应用（Windows `cmd /C start`、macOS `open`、Linux `xdg-open`）。
//!
//! 走系统关联而不是写死某个看图工具：用户在「打开方式」里换什么，这里就跟着生效，
//! 第三方看图应用不必在本程序里各接一遍。

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use super::App;
use crate::image_archive;

impl App {
    /// 打开会话里的一张图：原图落盘后交给系统默认应用。
    ///
    /// `key` 与图片块占位行同源（工具卡是 `call_id`，用户消息是 `image_key`）。
    /// 打开成功不写提示行——新窗口浮上来本身就是反馈，再在输入框上方留一句只会多一行噪音。
    pub(super) fn open_image_in_default_app(&mut self, key: &str) {
        let directory = image_archive::images_directory(&self.workspace);
        // 借用只在这一个表达式里：提示行要 `&mut self.state`，锁着 `previews` 就不能写。
        let saved = self
            .state
            .image_previews()
            .borrow_mut()
            .save_original(key, &directory);
        let message = match saved {
            Ok(path) => match open_with_default_app(&path) {
                Ok(()) => return,
                Err(error) => format!("打开图片失败：{error}"),
            },
            // 解码还没完成（或这张图解码失败、已经不在预览表里）：如实说，不要静默。
            Err(error) => format!("这张图打不开：{error}"),
        };
        self.state.show_notice_line(message, Instant::now());
    }
}

/// 用系统默认应用打开一个文件。
///
/// Windows 走 `cmd /C start`：`start` 是 cmd 的内建命令，且必须带一个标题占位（第一个参数
/// 为空串），否则带空格的路径会被吃掉当标题。三个平台的子进程都断掉标准流——
/// 这里的输出会直接写进全屏终端，一行杂字就能把画面弄花。
fn open_with_default_app(path: &Path) -> std::io::Result<()> {
    opener(path).spawn().map(|_| ())
}

/// 按平台拼出「交给默认应用」的命令（与 [`open_with_default_app`] 分开是为了能单测）。
fn opener(path: &Path) -> Command {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.arg("/C").arg("start").arg("");
        command
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 只核对命令的形状，不真的拉起进程：单测里点开一个看图窗口没有意义。
    #[test]
    fn the_opener_passes_the_path_to_the_platform_shell() {
        let path = PathBuf::from("/tmp/图 片.png");
        let command = opener(&path);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let program = command.get_program().to_string_lossy().into_owned();

        if cfg!(windows) {
            assert_eq!(program, "cmd");
            assert_eq!(
                args,
                vec![
                    "/C".to_string(),
                    "start".to_string(),
                    // 空标题占位：少了它，带空格的路径会被 start 当成窗口标题。
                    String::new(),
                    path.to_string_lossy().into_owned(),
                ]
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(program, "open");
            assert_eq!(args, vec![path.to_string_lossy().into_owned()]);
        } else {
            assert_eq!(program, "xdg-open");
            assert_eq!(args, vec![path.to_string_lossy().into_owned()]);
        }
    }
}
