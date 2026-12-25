//! 传完后在服务器上执行命令（如重启服务），把「传文件」延伸成「发布」。
//!
//! 命令模板里的变量由这里替换并做 shell 单引号转义：文件名可能含空格、引号或 `;`，
//! 直接拼接字符串轻则命令出错，重则执行了文件名里夹带的内容。

use super::client::ConnectionConfig;
use super::preflight::shell_quote;
use crate::activity::{self, Category};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Read;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 命令长时间没有任何输出才算超时（不是总时长）：重启类命令可能安静地跑几分钟。
const COMMAND_IDLE_TIMEOUT_MINUTES: u64 = 10;
const COMMAND_IDLE_TIMEOUT: Duration = Duration::from_secs(COMMAND_IDLE_TIMEOUT_MINUTES * 60);
/// 结果页只展示末尾若干行：出错信息几乎总在最后。
const OUTPUT_TAIL_LINES: usize = 40;
/// 写进活动日志的行数上限，防止 `tail -f` 之类的命令把日志刷爆。
const MAX_LOGGED_LINES: usize = 300;
const READ_BUFFER_BYTES: usize = 4096;
/// 一行最多攒多少字节。进度条之类只用回车刷新、从不换行的输出会一直攒下去，到这个长度就先当作一行输出。
const MAX_LINE_BYTES: usize = 16 * 1024;

/// 变量的取值来自本次传输；多文件时 `file_name`/`remote_path` 指最后一个文件，`files` 为全部文件名。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CommandContext {
    pub remote_dir: String,
    pub file_name: String,
    pub remote_path: String,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandOutcome {
    /// 便于用户核对的命令文本（变量已替换成带引号的值）；见 `expand_template`。
    pub command: String,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    pub output_tail: Vec<String>,
}

impl CommandOutcome {
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.cancelled && !self.timed_out
    }
}

/// 给人看的命令：把变量替换成带引号的值，用于日志和结果页上的「实际执行了什么」。
/// 它不是发给服务器的内容——真正执行的是 `exec_command`，值在那里作为参数单独传递。
/// 只替换已知变量名，模板里其他花括号（如 `${HOME}`、awk 脚本）原样保留。
pub fn expand_template(template: &str, ctx: &CommandContext) -> String {
    let files = ctx
        .files
        .iter()
        .map(|f| shell_quote(f))
        .collect::<Vec<_>>()
        .join(" ");
    let variables = [
        ("{remote_dir}", shell_quote(&ctx.remote_dir)),
        ("{file_name}", shell_quote(&ctx.file_name)),
        ("{remote_path}", shell_quote(&ctx.remote_path)),
        ("{files}", files),
    ];
    // 单遍扫描、只替换模板里出现的占位符：连续 replace 会把「已替换进去的值」再扫一遍，
    // 文件名里若带 `{files}` 之类的字样就会被二次展开、把引号拆开，夹带的内容随之被执行。
    let mut expanded = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        expanded.push_str(&rest[..start]);
        rest = &rest[start..];
        match variables.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, value)) => {
                expanded.push_str(value);
                rest = &rest[name.len()..];
            }
            None => {
                expanded.push('{');
                rest = &rest[1..];
            }
        }
    }
    expanded.push_str(rest);
    expanded
}

/// 模板里某个位置所处的引号环境，决定变量引用该怎么写才能得到「一个完整的词」。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Quoting {
    /// 不在引号里。
    Bare,
    /// 在单引号里：shell 不展开任何东西，要先闭合、引用变量、再重新打开。
    Single,
    /// 在双引号里：变量会展开，且不再分词。
    Double,
}

/// 脚本开头把位置参数存进这些变量，模板里的占位符改写成对它们的引用。
const VAR_REMOTE_DIR: &str = "RESILISS_REMOTE_DIR";
const VAR_FILE_NAME: &str = "RESILISS_FILE_NAME";
const VAR_REMOTE_PATH: &str = "RESILISS_REMOTE_PATH";
/// 前三个位置参数是上面三个变量，之后的全部是 `{files}`。
const FIXED_ARGUMENTS: usize = 3;

/// 在给定的引号环境下引用一个变量，结果总是恰好一个词、内容原样。
fn reference(variable: &str, quoting: Quoting) -> String {
    match quoting {
        Quoting::Bare => format!("\"${variable}\""),
        Quoting::Double => format!("${{{variable}}}"),
        Quoting::Single => format!("'\"${variable}\"'"),
    }
}

/// `{files}`：不在引号里时每个文件名各是一个词；在引号里时只能连成一个词（以空格分隔）。
fn reference_files(quoting: Quoting) -> &'static str {
    match quoting {
        Quoting::Bare => "\"$@\"",
        Quoting::Double => "$*",
        Quoting::Single => "'\"$*\"'",
    }
}

/// 把模板改写成脚本：占位符换成对 shell 变量的引用，变量的值另外作为参数传入（见 `exec_command`）。
///
/// 以前是把值做单引号转义后直接拼进命令文本。值单独出现时没问题，但模板写成
/// `echo "done {file_name}"` 时，拼进去的单引号在双引号里不起作用，文件名里的 `$(…)` 会被服务器执行。
/// 现在值永远不进入命令文本，shell 展开变量后也不会把结果再当代码解析，注入从机制上不成立。
/// 引号环境的判断只影响「展开结果是不是一个完整的词」，判断错了也不会变成代码执行。
fn script_for(template: &str) -> String {
    let variables = [
        ("{remote_dir}", VAR_REMOTE_DIR),
        ("{file_name}", VAR_FILE_NAME),
        ("{remote_path}", VAR_REMOTE_PATH),
    ];
    let mut script = String::with_capacity(template.len());
    let mut quoting = Quoting::Bare;
    let mut rest = template;
    while let Some(next) = rest.chars().next() {
        if next == '{' {
            if let Some((name, variable)) =
                variables.iter().find(|(name, _)| rest.starts_with(name))
            {
                script.push_str(&reference(variable, quoting));
                rest = &rest[name.len()..];
                continue;
            }
            if let Some(after) = rest.strip_prefix("{files}") {
                script.push_str(reference_files(quoting));
                rest = after;
                continue;
            }
        }
        let mut consumed = next.len_utf8();
        match (quoting, next) {
            // 反斜杠转义下一个字符（单引号里反斜杠没有特殊含义）：被转义的引号不改变环境。
            (Quoting::Bare | Quoting::Double, '\\') => {
                consumed += rest[consumed..].chars().next().map_or(0, char::len_utf8);
            }
            (Quoting::Bare, '\'') => quoting = Quoting::Single,
            (Quoting::Bare, '"') => quoting = Quoting::Double,
            (Quoting::Single, '\'') | (Quoting::Double, '"') => quoting = Quoting::Bare,
            _ => {}
        }
        script.push_str(&rest[..consumed]);
        rest = &rest[consumed..];
    }
    script
}

/// 发给服务器的完整命令行：`sh -c '<脚本>' resiliss <目录> <文件名> <路径> <文件…>`。
///
/// - 用 `sh -c` 包一层：用户的登录 shell 可能是 fish / csh，脚本语法不通用。
/// - 脚本第一行 `exec 2>&1` 合并 stderr：只读一个流，避免 stdout/stderr 分别阻塞造成死锁，也让
///   错误输出和正常输出按真实顺序交错。写在脚本内部而不是 `sh -c … 2>&1`：后者由登录 shell 解释，
///   csh / tcsh 会把它读成「参数 2，输出重定向到文件 1」，命令必然失败。
/// - 变量的值作为 `sh` 的位置参数传入，脚本开头存进变量后 `shift` 掉，剩下的 `$@` 就是 `{files}`。
fn exec_command(template: &str, ctx: &CommandContext) -> String {
    let script = format!(
        "exec 2>&1\n{VAR_REMOTE_DIR}=$1 {VAR_FILE_NAME}=$2 {VAR_REMOTE_PATH}=$3; shift {FIXED_ARGUMENTS}\n{}",
        script_for(template)
    );
    let arguments = [&ctx.remote_dir, &ctx.file_name, &ctx.remote_path]
        .into_iter()
        .chain(ctx.files.iter())
        .map(|value| shell_quote(value))
        .collect::<Vec<_>>()
        .join(" ");
    // `resiliss` 占住 $0 的位置（出错信息里显示为脚本名），真正的值从 $1 开始。
    format!("{} resiliss {arguments}", super::exec::sh(&script))
}

/// 命令在发给服务器之前就被停止时的说明：明确告诉用户服务器上什么都没有发生。
fn stopped_before_start() -> String {
    crate::tr!(
        "已在执行前停止，命令没有在服务器上运行",
        "Stopped before it started; the command did not run on the server"
    )
    .into()
}

pub fn run_remote_command(
    config: &ConnectionConfig,
    template: &str,
    ctx: &CommandContext,
    cancel: &AtomicBool,
    abort_socket: &Arc<Mutex<Option<TcpStream>>>,
    mut on_line: impl FnMut(&str),
) -> Result<CommandOutcome, String> {
    let command = expand_template(template, ctx);
    activity::info(
        Category::Command,
        crate::tr!(
            format!("开始执行：{command}"),
            format!("Running: {command}")
        ),
    );

    // 传输刚结束时会话还留在池里，直接接着用，命令不必等一次新的握手。
    let (session, socket) = super::pool::acquire(config).map_err(|e| e.to_string())?;
    if let Ok(mut holder) = abort_socket.lock() {
        *holder = Some(socket);
    }
    // 等命令输出时连接可能安静很久，需要 keepalive 维持 NAT / 防火墙上的连接；
    // 它带来的「读取提前超时」由下面的循环自己计时来消化。
    super::client::enable_keepalive(&session);

    // 建立连接的那几秒里无从打断（socket 还没登记），用户此时点的「停止」只置了标记。
    // 必须在把命令发给服务器之前兑现：否则界面报告「已停止」，重启脚本却已经在服务器上跑起来了。
    // 作为错误返回而不是「已取消」的结果，因为后者的含义是「远端进程可能仍在运行」，这里是确定没有运行。
    if cancel.load(Ordering::Relaxed) {
        log::info!("remote command cancelled before exec; nothing was sent to the server");
        return Err(stopped_before_start());
    }

    let mut channel = session.channel_session().map_err(|e| {
        crate::tr!(
            format!("无法打开命令通道: {e}"),
            format!("Cannot open command channel: {e}")
        )
    })?;
    channel.exec(&exec_command(template, ctx)).map_err(|e| {
        crate::tr!(
            format!("无法执行命令: {e}"),
            format!("Cannot run command: {e}")
        )
    })?;

    let mut tail: VecDeque<String> = VecDeque::with_capacity(OUTPUT_TAIL_LINES);
    let mut logged = 0_usize;
    // 按字节累积、凑齐一行再解码：一次读取的边界可能落在多字节字符（如中文）中间，
    // 逐次解码会把这个字符拆成两个乱码。
    let mut pending: Vec<u8> = Vec::new();
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    let mut timed_out = false;
    let mut last_output = Instant::now();

    let mut emit = |line: &str, tail: &mut VecDeque<String>, logged: &mut usize| {
        let line = line.trim_end_matches('\r');
        if tail.len() == OUTPUT_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line.to_string());
        if *logged < MAX_LOGGED_LINES {
            activity::info(Category::Command, format!("│ {line}"));
        }
        *logged += 1;
        on_line(line);
    };

    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match channel.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                last_output = Instant::now();
                pending.extend_from_slice(&buffer[..n]);
                while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=pos).collect();
                    emit(
                        String::from_utf8_lossy(&line[..pos]).as_ref(),
                        &mut tail,
                        &mut logged,
                    );
                }
                if pending.len() > MAX_LINE_BYTES {
                    emit(
                        String::from_utf8_lossy(&pending).as_ref(),
                        &mut tail,
                        &mut logged,
                    );
                    pending.clear();
                }
            }
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if e.kind() == std::io::ErrorKind::TimedOut {
                    // 会话的单次读取超时远短于这里允许的静默时长（并且 libssh2 在该发 keepalive 的
                    // 时刻也会让读取以超时返回），所以一次超时只说明「这段时间没输出」：
                    // 自己计时，静默满 COMMAND_IDLE_TIMEOUT 才放弃，否则安静跑几十秒的重启脚本会被误判。
                    if last_output.elapsed() < COMMAND_IDLE_TIMEOUT {
                        continue;
                    }
                    timed_out = true;
                    break;
                }
                return Err(crate::tr!(
                    format!("读取命令输出失败: {e}"),
                    format!("Failed to read command output: {e}")
                ));
            }
        }
    }
    if !pending.is_empty() {
        emit(
            String::from_utf8_lossy(&pending).as_ref(),
            &mut tail,
            &mut logged,
        );
    }
    if logged > MAX_LOGGED_LINES {
        activity::info(
            Category::Command,
            crate::tr!(
                format!("…另有 {} 行输出未写入日志", logged - MAX_LOGGED_LINES),
                format!(
                    "…{} more lines of output not logged",
                    logged - MAX_LOGGED_LINES
                )
            ),
        );
    }

    let cancelled = cancel.load(Ordering::Relaxed);
    let exit_code = if cancelled || timed_out {
        None
    } else {
        let _ = channel.wait_close();
        // 被信号结束的进程没有退出码，libssh2 此时给出的是默认值 0：不单独判断的话，
        // 一个被 kill 掉或崩溃的命令会被记成「执行成功」。
        match channel
            .exit_signal()
            .ok()
            .and_then(|signal| signal.exit_signal)
        {
            Some(signal) => {
                activity::error(
                    Category::Command,
                    crate::tr!(
                        format!("命令被信号 {signal} 终止"),
                        format!("Command was terminated by signal {signal}")
                    ),
                );
                None
            }
            None => channel.exit_status().ok(),
        }
    };

    let outcome = CommandOutcome {
        command,
        exit_code,
        cancelled,
        timed_out,
        output_tail: tail.into_iter().collect(),
    };
    record_outcome(&outcome);
    Ok(outcome)
}

fn record_outcome(outcome: &CommandOutcome) {
    if outcome.cancelled {
        activity::warn(
            Category::Command,
            crate::tr!(
                "命令已取消（远端进程可能仍在运行）",
                "Command cancelled (the remote process may still be running)"
            ),
        );
    } else if outcome.timed_out {
        activity::error(Category::Command, crate::tr!(
                format!("命令超过 {COMMAND_IDLE_TIMEOUT_MINUTES} 分钟没有任何输出，已停止等待"),
                format!("Command produced no output for {COMMAND_IDLE_TIMEOUT_MINUTES} minutes; stopped waiting")
            ));
    } else if outcome.succeeded() {
        activity::success(
            Category::Command,
            crate::tr!(
                "命令执行成功（退出码 0）",
                "Command succeeded (exit code 0)"
            ),
        );
    } else {
        let code = outcome.exit_code.map_or_else(
            || crate::tr!("未知", "unknown").to_string(),
            |c| c.to_string(),
        );
        activity::error(
            Category::Command,
            crate::tr!(
                format!("命令执行失败（退出码 {code}）"),
                format!("Command failed (exit code {code})")
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CommandContext {
        CommandContext {
            remote_dir: "/opt/my app/".into(),
            file_name: "it's.jar".into(),
            remote_path: "/opt/my app/it's.jar".into(),
            files: vec!["a.jar".into(), "b c.jar".into()],
        }
    }

    #[test]
    fn variables_are_shell_quoted() {
        let expanded = expand_template("cd {remote_dir} && java -jar {file_name}", &ctx());
        assert_eq!(expanded, r"cd '/opt/my app/' && java -jar 'it'\''s.jar'");
    }

    #[test]
    fn files_expand_to_separately_quoted_words() {
        assert_eq!(
            expand_template("ls {files}", &ctx()),
            "ls 'a.jar' 'b c.jar'"
        );
    }

    #[test]
    fn unknown_braces_are_left_alone() {
        let template = "echo ${HOME} && awk '{print $1}'";
        assert_eq!(expand_template(template, &ctx()), template);
    }

    #[test]
    fn injection_in_file_name_stays_literal() {
        let mut c = ctx();
        c.file_name = "x; rm -rf ~".into();
        assert_eq!(expand_template("ls {file_name}", &c), "ls 'x; rm -rf ~'");
    }

    #[test]
    fn placeholder_inside_a_value_is_not_expanded_again() {
        let mut c = ctx();
        c.file_name = "a;echo PWNED;#.txt".into();
        c.files = vec![c.file_name.clone(), "{files}".into()];
        // 文件名里的 `{files}` 必须保持字面量，仍在同一对单引号内。
        c.remote_path = "/opt/{files}".into();
        assert_eq!(
            expand_template("echo {remote_path} {file_name} {files}", &c),
            "echo '/opt/{files}' 'a;echo PWNED;#.txt' 'a;echo PWNED;#.txt' '{files}'"
        );
    }

    #[test]
    fn placeholders_become_variable_references_that_fit_their_quoting() {
        // 不在引号里：加上双引号，带空格的值仍是一个词。
        assert_eq!(
            script_for("cd {remote_dir} && java -jar {file_name}"),
            r#"cd "$RESILISS_REMOTE_DIR" && java -jar "$RESILISS_FILE_NAME""#
        );
        // 已在双引号里：直接引用，不能再插入引号把用户的引号拆开。
        assert_eq!(
            script_for(r#"echo "done {file_name} in {remote_dir}""#),
            r#"echo "done ${RESILISS_FILE_NAME} in ${RESILISS_REMOTE_DIR}""#
        );
        // 单引号里 shell 不展开变量：闭合、引用、再打开。
        assert_eq!(
            script_for("echo '{remote_path}'"),
            r#"echo ''"$RESILISS_REMOTE_PATH"''"#
        );
        // 被转义的引号不改变环境；未知的花括号原样保留。
        assert_eq!(
            script_for(r#"echo \" {file_name} ${HOME} {other}"#),
            r#"echo \" "$RESILISS_FILE_NAME" ${HOME} {other}"#
        );
        assert_eq!(script_for("ls {files}"), r#"ls "$@""#);
        assert_eq!(script_for(r#"echo "sent {files}""#), r#"echo "sent $*""#);
    }

    #[test]
    fn values_travel_as_arguments_and_never_enter_the_script() {
        let mut c = ctx();
        c.file_name = "$(touch /tmp/pwned).jar".into();
        let command = exec_command(r#"echo "deployed {file_name}""#, &c);
        // 脚本部分（第一个参数）里只有变量引用，没有文件名的任何内容。
        let script_end = command
            .find(" resiliss ")
            .expect("arguments follow the script");
        assert!(!command[..script_end].contains("touch"), "{command}");
        // 值在参数里，逐个做了单引号转义，顺序固定：目录、文件名、路径、然后是全部文件。
        assert!(command.ends_with(
            r#" resiliss '/opt/my app/' '$(touch /tmp/pwned).jar' '/opt/my app/it'\''s.jar' 'a.jar' 'b c.jar'"#
        ), "{command}");
        // 合并 stderr 写在脚本内部，由 sh 解释（登录 shell 是 csh 时外面的 `2>&1` 不通用）。
        assert!(command.starts_with("sh -c 'exec 2>&1\n"), "{command}");
    }
}
