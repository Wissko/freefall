//! freefall-app: Freefall's persistent Windows app, Drive mode for the
//! brain's MCP tools with the user in charge (`freefall_windows::app`), for
//! any MCP client. A GUI program: no console window. `--check` prints a
//! report and `--mcp-config claude|codex|json` an MCP server entry on
//! stdout, for a caller that redirects it.

#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(freefall_windows::app::run_app(std::env::args().collect()));
}
