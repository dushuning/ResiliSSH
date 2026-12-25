//! 独立的命令行可执行文件；全部逻辑在库里的 `cli` 模块，与图形界面共用同一套传输引擎。
//! 安装包里的 `resiliss` 是指向主程序的链接（主程序以这个名字被调用时走同一个 `cli::run`），
//! 这个独立版本用于基准测试、`cargo install` 和不带界面的环境。

fn main() {
    std::process::exit(resiliss_core::cli::run(std::env::args().skip(1).collect()));
}
