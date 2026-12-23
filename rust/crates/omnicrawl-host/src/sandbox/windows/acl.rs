use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, DENY_ACCESS,
    EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS, SE_FILE_OBJECT,
    TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    GetAce, InitializeSecurityDescriptor, MakeSelfRelativeSD, SetFileSecurityW,
    SetSecurityDescriptorDacl, ACE_HEADER, DACL_SECURITY_INFORMATION, SECURITY_DESCRIPTOR,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};

use super::base::*;
use super::environment::normalize_path;
use super::network::format_sid;

/// DACL 编辑的进程级串行化。
///
/// 「读 DACL → 加 ACE → 写回」不是原子操作：两条命令并发首次准备沙盒时，各自读到同一份
/// 旧 DACL，后者写回的内容会把前者刚加的 ACE 抹掉。症状极其误导——工作区突然「拒绝访问」，
/// 或容器内的 PowerShell 把相对路径解析到 `C:\`，看起来像路径写错。
/// 代价可以忽略：准备只在首次使用时发生一次。
static DACL_EDIT: Mutex<()> = Mutex::new(());

/// 给 `path` 加一条针对容器 SID 的 ACE。
///
/// `inherit` 为真时对目录做可继承授予（子项自动继承），文件用 `false`。
///
/// **可继承授予是昂贵的**：`SetNamedSecurityInfoW` 会把 ACE 立刻传播到整棵子树。
/// 实测 `D:\ProgramData\Anaconda3`（19.5 万文件 / 2.3 万目录）单次约 50 秒，
/// `C:\Program Files\nodejs` 约 39 秒。所以调用方必须先查 [`has_access`]，
/// 只在确实缺权时写——否则每次启动都要重付一次这个代价。
///
/// 不可继承（`inherit == false`）的授予走 [`write_non_inherited_dacl`]（`SetFileSecurityW`），
/// 耗时可忽略，见该函数的注释。
pub(super) fn grant(
    path: &Path,
    sid: *mut c_void,
    access: u32,
    inherit: bool,
) -> Result<(), String> {
    if crate::sandbox::elevation::is_elevated() {
        return apply_grant(path, sid, access, inherit);
    }
    // 普通权限进程自己没有 WRITE_DAC：交给启动时拉起的隐藏提权辅助进程执行。
    crate::sandbox::elevation::request_grant(&format_sid(sid), path, access, inherit)
}

/// 实际写 DACL：只在当前进程已是管理员令牌（或由提权辅助进程调用）时使用。
pub(super) fn apply_grant(
    path: &Path,
    sid: *mut c_void,
    access: u32,
    inherit: bool,
) -> Result<(), String> {
    edit_ace(path, sid, access, inherit, GRANT_ACCESS)
}

/// 给 `path` 加一条针对容器 SID 的**显式拒绝** ACE（`[sandbox.fs] deny`）。
///
/// Windows 访问检查里拒绝 ACE 优先于允许 ACE，所以它压得过继承下来的工作区全控授权：
/// 不需要先把允许 ACE 删掉。目录用可继承拒绝 ACE，把整棵子树一起封住。
pub(super) fn deny(
    path: &Path,
    sid: *mut c_void,
    access: u32,
    inherit: bool,
) -> Result<(), String> {
    if crate::sandbox::elevation::is_elevated() {
        return apply_deny(path, sid, access, inherit);
    }
    crate::sandbox::elevation::request_deny(&format_sid(sid), path, access, inherit)
}

/// 实际写拒绝 ACE：只在当前进程已是管理员令牌（或由提权辅助进程调用）时使用。
pub(super) fn apply_deny(
    path: &Path,
    sid: *mut c_void,
    access: u32,
    inherit: bool,
) -> Result<(), String> {
    edit_ace(path, sid, access, inherit, DENY_ACCESS)
}

/// 容器身份对 `path` 是否已具备 `access` 所需的权限（不写任何东西）。
///
/// **不能用 `GetEffectiveRightsFromAclW`**：它对 AppContainer 的 package SID 会给出
/// 「有权限」的错误答案（实测 `C:\Program Files\nodejs` 返回可读，容器内实际是「拒绝访问」），
/// 因为该函数只按 ACE 计算位掩码，不考虑受限令牌的访问检查路径。
/// 这里直接遍历 DACL，找针对本 SID 的显式允许 ACE。
pub(super) fn has_access(path: &Path, sid: *mut c_void, access: u32) -> bool {
    let Some((dacl, descriptor)) = read_dacl(path) else {
        return false;
    };
    let mut rights: u32 = 0;
    // SAFETY: dacl 由 GetNamedSecurityInfoW 返回，指向合法 ACL 结构；只读读取头两个字段。
    let count = unsafe { (*dacl).AceCount as u32 };
    for index in 0..count {
        let mut ace: *mut c_void = std::ptr::null_mut();
        // SAFETY: dacl 有效；ace 由系统借出，只在本次循环内使用。
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 || ace.is_null() {
            continue;
        }
        // SAFETY: ace 指向一个 ACE_HEADER 起始的合法结构；先读 4 字节头判断类型。
        let header = unsafe { std::ptr::read_unaligned(ace as *const ACE_HEADER) };
        let is_allow = header.AceType == ACCESS_ALLOWED_ACE_TYPE_LOCAL
            || header.AceType == ACCESS_ALLOWED_OBJECT_ACE_TYPE_LOCAL;
        if !is_allow {
            continue;
        }
        // SAFETY: 类型已知是「允许」型 ACE，前 8 字节布局为
        // (ACE_HEADER 4B | Mask 4B | SidStart 4B…)，够读到 Mask 与 SID 起始。
        let allowed = unsafe { std::ptr::read_unaligned((ace as *const u8).add(4) as *const u32) };
        let ace_sid = unsafe { (ace as *const u8).add(8) as *mut c_void };
        // SAFETY: ace_sid 指向 ACE 内嵌的 SID；与容器 SID 比较是纯读取。
        if equal_sid_in_ace(ace_sid, sid) {
            rights |= allowed;
        }
    }
    // SAFETY: descriptor 由 GetNamedSecurityInfoW 分配，这里归还一次。
    unsafe { LocalFree(descriptor) };
    rights & access == access
}

/// 读一个对象的 DACL，返回（DACL 指针，需要由调用方 `LocalFree` 的描述符）。
fn read_dacl(path: &Path) -> Option<(*mut windows_sys::Win32::Security::ACL, *mut c_void)> {
    let wide_path = wide(&path.to_string_lossy());
    let mut dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
    let mut descriptor: *mut c_void = std::ptr::null_mut();
    // SAFETY: 输出指针都指向本地变量；`descriptor` 由系统分配，调用方负责归还。
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 || dacl.is_null() {
        if !descriptor.is_null() {
            // SAFETY: 上面刚分配，这里归还一次。
            unsafe { LocalFree(descriptor) };
        }
        return None;
    }
    Some((dacl, descriptor))
}

/// 比较 ACE 内嵌的 SID 与目标 SID 是否相同（纯读取）。
///
/// `EqualSid` 需要 `Win32_Security_Authentication_Identity` 特性；这里按 SID 结构自己比，
/// 避免为一个比较多引一层特性。
fn equal_sid_in_ace(ace_sid: *mut c_void, sid: *mut c_void) -> bool {
    if ace_sid.is_null() || sid.is_null() {
        return false;
    }
    // SAFETY: 两边都是合法 SID 指针（ace_sid 来自 DACL 内嵌，sid 来自容器）。
    unsafe {
        let left = ace_sid as *const u8;
        let right = sid as *const u8;
        let left_len = *left.add(1) as usize;
        let right_len = *right.add(1) as usize;
        if left_len != right_len || left_len == 0 {
            return false;
        }
        // Revision(1) + SubAuthorityCount(1) + IdentifierAuthority(6) + SubAuthority*n
        let total = 8 + left_len * 4;
        std::slice::from_raw_parts(left, total) == std::slice::from_raw_parts(right, total)
    }
}

/// 撤掉针对容器 SID 的 ACE（测试与将来退出清理用）。
pub(super) fn revoke(path: &Path, sid: *mut c_void) -> Result<(), String> {
    if crate::sandbox::elevation::is_elevated() {
        return apply_revoke(path, sid);
    }
    crate::sandbox::elevation::request_revoke(&format_sid(sid), path)
}

/// 实际撤 ACE：只在当前进程已是管理员令牌（或由提权辅助进程调用）时使用。
pub(super) fn apply_revoke(path: &Path, sid: *mut c_void) -> Result<(), String> {
    edit_ace(path, sid, 0, false, REVOKE_ACCESS)
}

fn edit_ace(
    path: &Path,
    sid: *mut c_void,
    access: u32,
    inherit: bool,
    mode: i32,
) -> Result<(), String> {
    let _serial = DACL_EDIT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wide_path = wide(&path.to_string_lossy());
    let mut old_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
    let mut descriptor: *mut c_void = std::ptr::null_mut();

    // SAFETY: 输出指针都指向本地变量；`descriptor` 由系统分配，最后用 LocalFree 归还。
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut old_dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io_error(&format!("读取 {} 的 ACL", path.display()), status));
    }

    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: mode,
        grfInheritance: if inherit {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            0
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            // 这个字段在 TRUSTEE_IS_SID 下承载的就是 SID 指针本身（不是字符串）。
            ptstrName: sid as *mut u16,
        },
    };

    let mut new_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
    // SAFETY: 单条 entry，old_dacl 可空；new_dacl 由系统分配。
    let status = unsafe { SetEntriesInAclW(1, &entry, old_dacl, &mut new_dacl) };
    if status != 0 {
        // SAFETY: descriptor 由 GetNamedSecurityInfoW 分配，尚未被别的路径释放。
        unsafe { LocalFree(descriptor) };
        return Err(io_error(&format!("构造 {} 的 ACL", path.display()), status));
    }

    // 不可继承的授予走 `SetFileSecurityW` 快速路径：不触发全子树继承重算。
    // 可继承授予与撤销仍用 `SetNamedSecurityInfoW`——它们本来就需要把变更传播到子项
    //（撤销一条可继承 ACE 时也必须把子项上继承来的副本一并清掉）。
    let fast = mode == GRANT_ACCESS && !inherit;
    let status = if fast {
        write_non_inherited_dacl(path, new_dacl)
    } else {
        // SAFETY: new_dacl 有效；其余输出参数为空表示"不改"。
        unsafe {
            SetNamedSecurityInfoW(
                wide_path.as_ptr() as *mut u16,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new_dacl,
                std::ptr::null_mut(),
            )
        }
    };
    // SAFETY: 两块内存都由系统分配、都由本函数负责归还，且各自归还一次。
    unsafe {
        LocalFree(new_dacl as *mut c_void);
        LocalFree(descriptor);
    }
    if status != 0 {
        return Err(write_acl_error(path, status));
    }
    Ok(())
}

/// 只写这一层对象的 DACL，**不触发子树继承扫描**；返回 0 表示成功，否则是 Win32 错误码。
///
/// 背景（实测）：`SetNamedSecurityInfoW` 即便只加一条不可继承 ACE，也会遍历整棵子树
/// （2 万文件目录 4.4 秒；`D:\PythonProject` 33.3 秒；卷根 `D:\` 230.8 秒）。提权辅助进程
/// 是单线程串行处理的，一次 230 秒的卷根授予会把后面所有请求一起堵死，客户端 60 秒超时
/// 后还留下悬空 OVERLAPPED，最终把宿主进程写崩。
///
/// 换用 `SetFileSecurityW` + 自建的自相对安全描述符（只带 DACL，控制位 0，不带
/// `SE_DACL_AUTO_INHERIT_REQ`）后，实测同一 2 万文件目录 1.2ms、子项一个都不变。
/// 注意这里只适用于 `inherit == false` 的授予：可继承 ACE 需要传播给子项，仍须走
/// `SetNamedSecurityInfoW`。
fn write_non_inherited_dacl(path: &Path, new_dacl: *mut windows_sys::Win32::Security::ACL) -> u32 {
    /// `SECURITY_DESCRIPTOR_REVISION`（windows-sys 0.52 未导出该常量）。
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    // 绝对格式 SD：只装 DACL。
    let mut absolute: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let absolute_ptr = &mut absolute as *mut SECURITY_DESCRIPTOR as *mut c_void;
    // SAFETY: absolute 是本地变量，大小由类型保证。
    if unsafe { InitializeSecurityDescriptor(absolute_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
        return unsafe { GetLastError() };
    }
    // SAFETY: absolute 已初始化；new_dacl 有效且在本函数返回前不会被释放。
    if unsafe { SetSecurityDescriptorDacl(absolute_ptr, 1, new_dacl, 0) } == 0 {
        return unsafe { GetLastError() };
    }
    // 先问所需长度，再生成自相对副本（SetFileSecurityW 要求自相对格式）。
    let mut length: u32 = 0;
    // SAFETY: 传入空缓冲区只是查询长度，返回值必然为 0、长度写入 length。
    unsafe { MakeSelfRelativeSD(absolute_ptr, std::ptr::null_mut(), &mut length) };
    if length == 0 {
        return unsafe { GetLastError() };
    }
    let mut relative = vec![0u8; length as usize];
    // SAFETY: relative 的容量是刚查询到的 length，足够容纳转换结果。
    if unsafe {
        MakeSelfRelativeSD(
            absolute_ptr,
            relative.as_mut_ptr() as *mut c_void,
            &mut length,
        )
    } == 0
    {
        return unsafe { GetLastError() };
    }
    let wide_path = wide(&path.to_string_lossy());
    // SAFETY: wide_path 以 NUL 结尾；relative 有效且在本调用期间存活。
    let ok = unsafe {
        SetFileSecurityW(
            wide_path.as_ptr(),
            DACL_SECURITY_INFORMATION,
            relative.as_mut_ptr() as *mut c_void,
        )
    };
    if ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    }
}

/// `SetNamedSecurityInfoW` 失败时的可读错误。
///
/// 错误码 5（`ERROR_ACCESS_DENIED`）是这里最常见、也最容易被误读的一种：它表示当前令牌
/// 对目标目录没有 `WRITE_DAC`。UAC 过滤令牌下 `Administrators` 组只作「拒绝」用，
/// 而工作区从父目录继承的 ACL 只给了 `Authenticated Users` 修改（不含「更改权限」），
/// 目录所有者又是 `BUILTIN\Administrators`——于是管理员账户下仍报「写入 … 的 ACL 失败：
/// 拒绝访问」。这里把原因与出路直接写进错误，而不是让用户去猜错误码。
fn write_acl_error(path: &Path, code: u32) -> String {
    if code != 5 {
        return io_error(&format!("写入 {} 的 ACL", path.display()), code);
    }
    format!(
        "写入 {} 的 ACL失败（错误码 5）：拒绝访问。\
         当前进程没有修改该目录权限的权限（缺少「更改权限」/WRITE_DAC，通常是因为未以管理员身份运行，\
         且该目录由管理员创建、普通用户只有修改权）。\
         解决办法：以管理员身份运行 OmniCrawl（沙盒启用时启动会自动请求 UAC 提权），\
         或为当前用户补授完全控制后重试：icacls \"{}\" /grant \"%USERNAME%\":(OI)(CI)F",
        path.display(),
        path.display()
    )
}

/// 给通往 `target` 的每一级父目录补「只遍历」权。
///
/// AppContainer 是受限令牌：受限 SID 链里只有 package SID，用户自己的 ACE 一律不参与
/// 访问检查。所以即便工作区自己授了权，父目录没有 package SID 的遍历权时，进程也到不了
/// 工作区——表现为「路径不存在」而不是「拒绝访问」，极易误判。
///
/// **先查再写**：只有当前权限不够遍历时才改 DACL。给卷根（`D:\`）写可继承 ACE 会触发
/// 全卷继承传播，实测一次 108 秒；不可继承的只遍历 ACE 走 `SetFileSecurityW` 快速路径，
/// 每级毫秒级（见 [`write_non_inherited_dacl`]）。
pub(super) fn grant_ancestors(target: &Path, sid: *mut c_void, granted: &mut Vec<PathBuf>) {
    let mut current = target.parent();
    while let Some(directory) = current {
        if directory.as_os_str().is_empty() {
            break;
        }
        if !granted.iter().any(|entry| entry == directory) {
            if !can_traverse(directory, sid) {
                // 失败不致命：卷根等位置可能不允许改 DACL，而它多半已经可遍历。
                let _ = grant(directory, sid, TRAVERSE_ONLY, false);
            }
            granted.push(directory.to_path_buf());
        }
        current = directory.parent();
    }
}

/// 需要容器可遍历的系统盘根。
///
/// 目前只有系统盘（`%SystemDrive%`，即 `%SystemRoot%` 所在盘）：PowerShell 7 启动时要建立
/// 该盘的同名驱动器去加载自己的内置模块，缺这条 ACE 就整个 cmdlet 体系失效
/// （见 `Isolation::prepare` 里的论证）。其它盘不参与解释器启动，不必开口子。
pub(super) fn system_drive_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for key in ["SystemDrive", "SystemRoot"] {
        let Some(value) = std::env::var(key)
            .ok()
            .filter(|value| !value.trim().is_empty())
        else {
            continue;
        };
        let path = PathBuf::from(value);
        // `SystemRoot` 是 `C:\Windows`，取到盘符根才是驱动器根。
        let root = if key == "SystemDrive" {
            path
        } else {
            match path.components().next() {
                Some(component) => PathBuf::from(component.as_os_str()).join("\\"),
                None => continue,
            }
        };
        if root.is_dir()
            && !roots.iter().any(|entry| {
                normalize_path(&entry.to_string_lossy()) == normalize_path(&root.to_string_lossy())
            })
        {
            roots.push(root);
        }
    }
    roots
}

/// 容器身份对 `path` 是否已有遍历权（不写任何东西）。
pub(super) fn can_traverse(path: &Path, sid: *mut c_void) -> bool {
    // 只需「能穿过」：`FILE_TRAVERSE`(0x20) 与 `FILE_READ_ATTRIBUTES`(0x80)。
    // 用与 `has_access` 同一套显式 ACE 检查：`GetEffectiveRightsFromAclW` 对 AppContainer
    // 的 package SID 会给出错误答案（实测把不可读的目录判成可读）。
    has_access(path, sid, 0x0000_0020 | 0x0000_0080)
}
