//! SHELL32, COMDLG32, COMCTL32 and IMM32: the few entry points the game
//! imports, with the behaviour of a system where the user cancels every
//! common dialog and no input method is active.

use super::abi::{Ctx, stdcall};
use super::kernel32::Enc;
use super::table::HostTable;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    t.add("shell32", "ShellExecuteA", stdcall!(shell_execute_a));
    t.add("shell32", "Shell_NotifyIconA", stdcall!(shell_notify_icon_a));
    t.add("comdlg32", "GetSaveFileNameA", stdcall!(get_file_name_a));
    t.add("comdlg32", "GetOpenFileNameA", stdcall!(get_file_name_a));
    t.add("comdlg32", "ChooseColorA", stdcall!(choose_color_a));
    t.add("comdlg32", "CommDlgExtendedError", stdcall!(comm_dlg_extended_error));
    t.add("comctl32", "#17", stdcall!(init_common_controls));
    t.add("comctl32", "InitCommonControls", stdcall!(init_common_controls));
    t.add("comctl32", "InitCommonControlsEx", stdcall!(init_common_controls_ex));
    t.add("imm32", "ImmAssociateContext", stdcall!(imm_associate_context));
    t.add("imm32", "ImmGetContext", stdcall!(imm_get_context));
    t.add("imm32", "ImmReleaseContext", stdcall!(imm_release_context));
}

/// Opening documents and URLs on the host is not done; the call reports
/// success so callers carry on.
fn shell_execute_a(ctx: &mut Ctx, _hwnd: u32, op: u32, file: u32, params: u32, _dir: u32, _show: i32) -> Result<u32, Fault> {
    let mem = ctx.mem();
    let op = Enc::A.read_opt(mem, op)?.unwrap_or_else(|| "open".into());
    let file = Enc::A.read_opt(mem, file)?.unwrap_or_default();
    let params = Enc::A.read_opt(mem, params)?.unwrap_or_default();
    eprintln!("xiii-recomp: ShellExecute({op}, {file} {params}) not performed");
    Ok(33)
}

fn shell_notify_icon_a(_ctx: &mut Ctx, _message: u32, _data: u32) -> bool {
    true
}

/// The user cancelled the dialog.
fn get_file_name_a(_ctx: &mut Ctx, _ofn: u32) -> bool {
    false
}

fn choose_color_a(_ctx: &mut Ctx, _cc: u32) -> bool {
    false
}

fn comm_dlg_extended_error(_ctx: &mut Ctx) -> u32 {
    0
}

fn init_common_controls(_ctx: &mut Ctx) {}

fn init_common_controls_ex(_ctx: &mut Ctx, _init: u32) -> bool {
    true
}

fn imm_associate_context(_ctx: &mut Ctx, _hwnd: u32, _himc: u32) -> u32 {
    0
}

fn imm_get_context(_ctx: &mut Ctx, _hwnd: u32) -> u32 {
    0
}

fn imm_release_context(_ctx: &mut Ctx, _hwnd: u32, _himc: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use crate::win32::testing::TestEnv;

    #[test]
    fn dialogs_cancel_and_shell_reports_success() {
        let mut env = TestEnv::new();
        let ofn = env.alloc(88);
        assert_eq!(env.call("comdlg32", "GetSaveFileNameA", &[ofn]), 0);
        assert_eq!(env.call("comdlg32", "CommDlgExtendedError", &[]), 0);
        assert_eq!(env.call("comdlg32", "ChooseColorA", &[ofn]), 0);
        let file = env.cstr("http://example.invalid/");
        assert!(env.call("shell32", "ShellExecuteA", &[0, 0, file, 0, 0, 1]) > 32);
        env.call("comctl32", "#17", &[]);
        assert_eq!(env.call("imm32", "ImmAssociateContext", &[0x10, 0]), 0);
    }
}
