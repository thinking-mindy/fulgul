// GUI app on Windows. A console subsystem would open a cmd window for Fulgul
// and for every command it starts.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(not(mobile))]
fn main() {
    fulgul_lib::run()
}

#[cfg(mobile)]
#[no_mangle]
#[inline(never)]
pub extern "C" fn main() {
    fulgul_lib::run()
}
