# Source this in Git Bash on Windows when using the GNU Rust toolchain + WinLibs MinGW.
# (Not needed with the MSVC toolchain.)
export PATH="$HOME/.cargo/bin:$(ls -d /c/Users/$USERNAME/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT*/mingw64/bin 2>/dev/null | head -1):$PATH"
