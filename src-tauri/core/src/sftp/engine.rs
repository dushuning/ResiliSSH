//! 上传和下载共用的传输骨架：起并行连接、主连接的「连接 → 干活 → 失败则退避重连」循环、
//! 辅助连接的循环，以及收尾。
//!
//! 两个方向真正不同的只有「一轮里具体做什么」：怎么准备、数据往哪边读写、怎么校验、怎么换成正式文件。
//! 那部分留在 upload.rs / download.rs 里，通过 [`Direction`] 交给这里调用。连接什么时候重建、
//! 重试提示怎么写、出错的会话怎么丢弃、断点什么时候补写——这些规则只在这里写一遍，
//! 改重试策略时不会出现一个方向改了、另一个方向忘了的情况。

use super::client::{
    connect_session, hurry_failed_session, AbortHandles, ConnectError, ConnectionConfig,
    SftpSession,
};
use super::exec::ExecGate;
use super::plan::{watch_for_stalls, PlanStatus, TransferPlan};
use super::pool;
use super::transfer_common::{
    ensure_not_cancelled, increment_retry_count, sleep_backoff, CleanRun, FinalVerification,
    ProgressCallback, RetryCallback, SavePacer, TransferCheckpoint, TransferError,
    VerificationRecord,
};
use crate::retry::{whole_seconds, Backoff};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

/// 没有任务可领、但别的连接还在传时，多久再看一眼队列。
pub(super) const PLAN_POLL: Duration = Duration::from_millis(100);
/// 连接空等超过这么久，再用它之前要先探活。
pub(super) const IDLE_PROBE_AFTER: Duration = Duration::from_secs(5);

/// 传输过程中通知调用方的回调，两个方向相同。
pub struct TransferCallbacks {
    pub on_progress: ProgressCallback,
    pub on_retry: RetryCallback,
    /// 长时间没有字节进度的步骤（校验、读回）用它刷新「还活着」的心跳，避免被误判为卡死。
    pub on_activity: Box<dyn Fn() + Send + Sync>,
}

/// 一次传输中各连接共享、且两个方向都有的状态。方向特有的部分由各自的结构体另外持有。
pub(super) struct Core<'a, C: TransferCheckpoint> {
    pub cancel: &'a AtomicBool,
    pub strict: &'a AtomicBool,
    pub checkpoint: &'a Mutex<C>,
    pub callbacks: &'a TransferCallbacks,
    pub aborts: &'a AbortHandles,
    pub plan: TransferPlan<C::Error>,
    /// 服务器是否允许执行命令，各连接共用一次探测的结论。
    pub exec: ExecGate,
    /// 最终是否做过整文件哈希，传输结束时作为结果返回。
    pub verification: VerificationRecord,
    /// 断点写盘的节拍（见 CHECKPOINT_SAVE_INTERVAL）。
    pub saver: SavePacer,
    /// 是否一口气传完；决定服务器算不了哈希时能否免去把整个文件再读一遍。
    pub clean_run: CleanRun,
}

impl<'a, C: TransferCheckpoint> Core<'a, C> {
    pub fn new(
        cancel: &'a AtomicBool,
        strict: &'a AtomicBool,
        checkpoint: &'a Mutex<C>,
        callbacks: &'a TransferCallbacks,
        aborts: &'a AbortHandles,
    ) -> Self {
        Self {
            cancel,
            strict,
            checkpoint,
            callbacks,
            aborts,
            plan: TransferPlan::new(),
            exec: ExecGate::default(),
            verification: VerificationRecord::default(),
            saver: SavePacer::default(),
            clean_run: CleanRun::default(),
        }
    }

    /// 已写入目标端的字节数；读不到断点（锁中毒）时按 0 处理，只影响提示文字和退避时长。
    pub fn transferred(&self) -> u64 {
        self.checkpoint
            .lock()
            .map(|cp| cp.transferred_bytes())
            .unwrap_or(0)
    }
}

/// 主连接一轮工作的结果。
pub(super) enum Round {
    /// 这一步完成了，但还有下一步要在同一条连接上接着做（上传：数据已校验，下一轮替换正式文件）。
    /// 分成两轮是为了让后一步失败时只重试后一步，不重传数据。
    Continue,
    /// 整个传输完成。
    Done,
}

/// 一个传输方向向骨架提供的东西。
pub(super) trait Direction: Sync {
    type Checkpoint: TransferCheckpoint<Error = Self::Error> + Send;
    type Error: TransferError + std::fmt::Display + Send;
    /// 主连接跨重连保留的状态（如上传的分片大小、是否已校验只差替换）。
    type Lead;
    /// 每条辅助连接跨重连保留的状态。
    type Helper: Default;

    /// 日志和线程名里用的方向名。
    const NAME: &'static str;

    fn core(&self) -> &Core<'_, Self::Checkpoint>;

    /// 这个错误重连也不会好（权限、路径、源文件变了）：不再重试，直接报给用户。
    fn is_permanent(error: &Self::Error) -> bool;

    /// 立刻把断点（下载还有数据）落盘，不看节拍。
    fn persist_now(&self) -> Result<(), Self::Error>;

    /// 主连接在一条可用的会话上做一轮：必要时准备，然后传输、校验、替换。
    fn lead_round(
        &self,
        session: &SftpSession,
        connection: u64,
        lead: &mut Self::Lead,
    ) -> Result<Round, Self::Error>;

    /// 主连接这一轮因可重试的错误失败后调用（上传据此调小分片）。
    fn lead_interrupted(_lead: &mut Self::Lead) {}

    /// 准备阶段是否已经确定了目标；之前辅助连接没有活可干。
    fn ready_for_helpers(&self) -> bool;

    /// 辅助连接在一条新建的会话上从队列领任务，传到没有任务为止。
    fn helper_round(
        &self,
        session: &SftpSession,
        connection: u64,
        helper: &mut Self::Helper,
    ) -> Result<(), Self::Error>;

    /// 辅助连接这一轮因可重试的错误失败后调用。
    fn helper_interrupted(_helper: &mut Self::Helper) {}
}

/// 跑完一次传输：起 `helpers` 条辅助连接和卡死看门狗，主连接在当前线程上工作，全部结束后收尾。
pub(super) fn run<D: Direction>(
    config: &ConnectionConfig,
    direction: &D,
    mut lead: D::Lead,
    helpers: usize,
) -> Result<FinalVerification, D::Error> {
    let core = direction.core();
    thread::scope(|scope| {
        // 辅助线程先按数量起好；它们只在有任务可领时才真正建立连接，小文件不会多出任何连接。
        for index in 1..=helpers {
            let spawned = thread::Builder::new()
                .name(format!("{}-conn-{index}", D::NAME))
                .spawn_scoped(scope, move || helper_loop(config, direction, index));
            if let Err(e) = spawned {
                // 起不了线程只是少一条并行连接，主连接照常传完。
                log::warn!("cannot start parallel {} connection {index}: {e}", D::NAME);
            }
        }
        // 后台盯着卡死的连接；发送端在本作用域结束时被丢弃，它随即退出。
        let (stop_watch, watch_stopped) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || watch_for_stalls(&core.plan, core.aborts, watch_stopped));

        let result = lead_loop(config, direction, &mut lead);
        drop(stop_watch);
        core.plan.finish();
        // 无论成败都打断还登记着的连接（成功时主连接已交还连接池、不在其中，剩下的只有辅助连接）：
        // 辅助连接若正卡在一条已经死掉的连接上做收尾，会让一个早已传完并校验通过的任务迟迟不结束。
        core.aborts.abort_all();
        if result.is_err() {
            // 断点是按节拍落盘的，最后不到一个间隔的进度还只在内存里：以错误或取消结束时补写一次，
            // 用户下次续传才不会白白重传这一小段。写不成不改变本次的结果，只记日志。
            if let Err(error) = direction.persist_now() {
                log::warn!("{}_final_checkpoint_failed error={error}", D::NAME);
            }
        }
        result.map(|()| core.verification.outcome())
    })
}

/// 主连接：负责准备、对用户可见的重连提示、最终校验与替换；传输阶段与辅助连接一样从队列领任务。
fn lead_loop<D: Direction>(
    config: &ConnectionConfig,
    direction: &D,
    lead: &mut D::Lead,
) -> Result<(), D::Error> {
    let core = direction.core();
    let (checkpoint, callbacks) = (core.checkpoint, core.callbacks);
    let mut backoff = Backoff::new();
    let mut session: Option<(SftpSession, u64)> = None;
    // 第一次连接优先接手预检刚用过的会话，省掉一次完整握手；之后的重连一律新建。
    let mut first_connect = true;
    let mark_failed = || -> Result<(), D::Error> {
        checkpoint
            .lock()
            .map_err(|e| D::Error::sftp(e.to_string()))?
            .mark_failed();
        Ok(())
    };

    loop {
        ensure_not_cancelled(core.cancel, checkpoint)?;

        if session.is_none() {
            let connected = if std::mem::take(&mut first_connect) {
                pool::acquire(config)
            } else {
                connect_session(config)
            };
            match connected {
                Ok((s, abort_socket)) => session = Some((s, core.aborts.register(abort_socket))),
                Err(err) => {
                    if core.cancel.load(Ordering::Relaxed) {
                        return Err(D::Error::cancelled());
                    }
                    if err.is_permanent() {
                        log::error!("connect failed permanently, stop retrying: {err}");
                        return Err(D::Error::connect(err));
                    }
                    let retry_count = increment_retry_count(checkpoint)?;
                    let transferred = core.transferred();
                    let backoff_ms = backoff.next_delay_ms(transferred);
                    let message = connect_retry_message(&err, transferred, backoff_ms);
                    log::warn!("{} retry #{retry_count}: {message}", D::NAME);
                    (callbacks.on_retry)(retry_count, backoff_ms, &message);
                    sleep_backoff::<D::Error>(core.cancel, backoff_ms)?;
                    continue;
                }
            }
        }

        let (active_session, connection) = session.as_ref().unwrap();
        match direction.lead_round(active_session, *connection, lead) {
            Ok(Round::Continue) => {}
            Ok(Round::Done) => {
                // 会话还完好：留给紧接着的下一步（批量中的下一个文件、传完后命令）复用。
                if let Some((session, abort_id)) = session.take() {
                    if let Some(abort) = core.aborts.remove(abort_id) {
                        pool::release(config, session, abort);
                    }
                }
                return Ok(());
            }
            Err(err) if err.is_cancelled() => {
                mark_failed()?;
                return Err(err);
            }
            Err(err) => {
                if core.cancel.load(Ordering::Relaxed) {
                    return Err(D::Error::cancelled());
                }
                if D::is_permanent(&err) {
                    mark_failed()?;
                    return Err(err);
                }

                let retry_count = increment_retry_count(checkpoint)?;
                core.clean_run.interrupt();
                if let Some((failed_session, abort_id)) = session.take() {
                    // 先打断再丢弃：会话（连同它的 SFTP 通道）析构时还要向服务器道别，
                    // 在一条死连接上会空等一次超时。
                    core.aborts.abort(abort_id);
                    hurry_failed_session(&failed_session);
                    drop(failed_session);
                    core.aborts.remove(abort_id);
                }
                D::lead_interrupted(lead);
                let backoff_ms = backoff.next_delay_ms(core.transferred());
                let wait = whole_seconds(backoff_ms);
                let message = crate::tr!(
                    format!("传输中断（{err}），{wait} 秒后重连续传"),
                    format!("Transfer interrupted ({err}), reconnecting to resume in {wait} s")
                );
                log::warn!("{} retry #{retry_count}: {message}", D::NAME);
                (callbacks.on_retry)(retry_count, backoff_ms, &message);
                sleep_backoff::<D::Error>(core.cancel, backoff_ms)?;
            }
        }
    }
}

/// 连不上时给用户看的重试提示；已经传过一部分时说明会接着传，免得用户以为要从头再来。
fn connect_retry_message(err: &ConnectError, transferred: u64, backoff_ms: u64) -> String {
    let wait = whole_seconds(backoff_ms);
    if transferred > 0 {
        crate::tr!(
            format!("连接失败（已传 {transferred} 字节），{wait} 秒后重连续传: {err}"),
            format!(
                "Connection failed ({transferred} bytes sent), reconnecting to resume in {wait} s: {err}"
            )
        )
    } else {
        crate::tr!(
            format!("连接失败，{wait} 秒后重试: {err}"),
            format!("Connection failed, retrying in {wait} s: {err}")
        )
    }
}

/// 辅助连接：只在有任务可领时才建立连接，默默地传、默默地重连；它的失败不打扰用户
/// （主连接还在工作，进度仍在前进），只有「重连也不会好」的错误才交给主连接上报。
fn helper_loop<D: Direction>(config: &ConnectionConfig, direction: &D, index: usize) {
    let core = direction.core();
    let mut backoff = Backoff::new();
    let mut helper = D::Helper::default();
    loop {
        if core.cancel.load(Ordering::Relaxed) {
            return;
        }
        match core.plan.status() {
            PlanStatus::Done => return,
            PlanStatus::Wait => {
                thread::sleep(PLAN_POLL);
                continue;
            }
            PlanStatus::Work => {}
        }
        if !direction.ready_for_helpers() {
            return;
        }

        let result =
            connect_session(config)
                .map_err(D::Error::connect)
                .and_then(|(session, abort)| {
                    let abort_id = core.aborts.register(abort);
                    log::debug!(
                        "parallel {} thread {index} now uses connection {abort_id}",
                        D::NAME
                    );
                    let result = direction.helper_round(&session, abort_id, &mut helper);
                    log::debug!(
                        "connection {abort_id}: helper round returned (ok={})",
                        result.is_ok()
                    );
                    core.aborts.remove(abort_id);
                    result
                });
        match result {
            Ok(()) => return,
            Err(err) if err.is_cancelled() => return,
            Err(err) if D::is_permanent(&err) => {
                log::error!(
                    "parallel {} connection {index} failed permanently: {err}",
                    D::NAME
                );
                // 连不上（如服务器限制了同一来源的连接数）只是少一条并行连接；
                // 传输过程中的永久错误（权限、路径）则对整个任务成立，交给主连接上报。
                if !err.is_connect() {
                    core.plan.fail(err);
                }
                return;
            }
            Err(err) => {
                core.clean_run.interrupt();
                D::helper_interrupted(&mut helper);
                let delay = backoff.next_delay_ms(core.transferred());
                log::warn!(
                    "parallel {} thread {index} interrupted ({err}), retrying in {delay}ms",
                    D::NAME
                );
                if sleep_backoff::<D::Error>(core.cancel, delay).is_err() {
                    return;
                }
            }
        }
    }
}
