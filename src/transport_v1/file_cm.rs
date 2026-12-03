//! Connection-manager owner for file work admitted by the native file pipe.

mod jobs;

use super::file_ipc::{
    accept_file_io, CloseReason, CmEvent, CmIo, ControlEvent, Disposition, Grant, ResultKind,
};
use crate::{
    ipc::{Connection, Data},
    ui_cm_interface::{set_file_click_time, ConnectionManager, InvokeUiCM},
};
use hbb_common::{
    anyhow::{ensure, Context},
    log,
    tokio::{
        self,
        runtime::Handle,
        task::{self, JoinHandle},
        time::{Duration, Instant},
    },
    ResultType,
};
use jobs::{Completion, FileJobs, FinishedWork, Settlement};
use std::{collections::VecDeque, future::pending};

pub(crate) struct Probe {
    pub(crate) version: u32,
    pub(crate) connection: i32,
    pub(crate) generation: u64,
    pub(crate) metadata: u32,
    pub(crate) block: u32,
}

pub(crate) async fn run<T: InvokeUiCM>(
    stream: Connection,
    mut ui: ConnectionManager<T>,
    probe: Probe,
) {
    let accepted = accept_file_io(
        stream,
        probe.version,
        probe.connection,
        probe.generation,
        probe.metadata,
        probe.block,
        Instant::now() + Duration::from_secs(1),
    )
    .await;
    let mut io = match accepted {
        Ok(io) => io,
        Err(error) => {
            log::debug!("CM file negotiation ended: {error}");
            return;
        }
    };
    let mut row = None;
    let reason = match drive(&mut io, &mut ui, &mut row).await {
        Ok(reason) => reason,
        Err(error) => {
            log::debug!("CM file attachment ended: {error}");
            io.control.abort(CloseReason::ControlLost);
            CloseReason::ControlLost
        }
    };
    if let Some(id) = row {
        ui.remove_file_connection(id, &io.control, reason != CloseReason::Disconnected);
    }
}

async fn drive<T: InvokeUiCM>(
    io: &mut CmIo,
    ui: &mut ConnectionManager<T>,
    row: &mut Option<i32>,
) -> ResultType<CloseReason> {
    let control = io.control.clone();
    let terminal = control.terminal();
    tokio::pin!(terminal);
    let mut jobs = FileJobs::default();
    let mut work: Option<JoinHandle<FinishedWork>> = None;
    let mut receipt: Option<(Grant, ResultKind, Settlement)> = None;
    let mut invalidated_work = false;
    let mut cancellations = VecDeque::new();

    loop {
        if work.is_none() {
            if let Some(origin) = cancellations.pop_front() {
                if let Some((_, _, settlement)) = &mut receipt {
                    if settlement.origin == Some(origin) {
                        *settlement = Settlement::default();
                    }
                }
                let jobs = std::mem::take(&mut jobs);
                let control = control.clone();
                work = Some(task::spawn_blocking(move || jobs.cancel(origin, &control)));
            }
        }
        tokio::select! {
            biased;
            reason = &mut terminal => return Ok(reason),
            event = io.controls.recv() => {
                match event.context("CM file control owner closed")? {
                    ControlEvent::Ui(login @ Data::Login { .. }) => {
                        *row = Some(ui.file_login(login, control.clone())?);
                    }
                    ControlEvent::Ui(Data::ClickTime(ms)) => set_file_click_time(ms),
                    ControlEvent::Ui(Data::FileTransferLog((action, data))) => {
                        ui.ui_handler.file_transfer_log(&action, &data);
                    }
                    ControlEvent::CancelJob(origin) => {
                        ensure!(cancellations.len() < 8, "CM file cancellation owner unavailable");
                        cancellations.push_back(origin);
                    }
                    ControlEvent::Acknowledged(_) => {
                        jobs = FileJobs::default();
                        invalidated_work = work.is_some();
                        cancellations.clear();
                    }
                    _ => hbb_common::bail!("Unexpected CM file control event"),
                }
            }
            finished = async {
                match work.as_mut() {
                    Some(work) => work.await,
                    None => pending().await,
                }
            } => {
                work = None;
                let FinishedWork { jobs: returned, completion } = finished?;
                let invalidated = std::mem::take(&mut invalidated_work);
                if !invalidated {
                    jobs = returned;
                }
                match completion {
                    Completion::Request(request, result) => {
                        let grant = request.grant;
                        let output = result?;
                        if io.current(grant) {
                            io.respond(request, output.kind, output.body)?;
                        } else {
                            io.discard(request)?;
                        }
                        let settlement = if invalidated { Settlement::default() } else { output.settlement };
                        receipt = Some((grant, output.kind, settlement));
                    }
                    Completion::Cancel(origin, Some(audit)) if !invalidated && control.grant_admitted(origin) => {
                        ui.ui_handler.file_transfer_log(audit.action, &audit.data);
                    }
                    Completion::Cancel(..) => {}
                }
            }
            event = io.events.recv(), if work.is_none() => {
                match event.context("CM file input owner closed")? {
                    CmEvent::Request(request) => {
                        ensure!(receipt.is_none(), "CM file grant arrived before release");
                        let grant = request.grant;
                        if io.current(grant) {
                            let permitted = io.guard(grant);
                            let jobs = std::mem::take(&mut jobs);
                            let runtime = Handle::current();
                            // The legacy job helpers mix native synchronous I/O with Tokio files.
                            // Keep their entire step on the blocking pool of this same runtime.
                            work = Some(task::spawn_blocking(move || {
                                runtime.block_on(jobs.process(request, permitted))
                            }));
                        } else {
                            io.discard(request)?;
                            receipt = Some((grant, ResultKind::None, Settlement::default()));
                        }
                    }
                    CmEvent::Released(grant, disposition, admitted) => {
                        let (expected, kind, settlement) = receipt.take()
                            .context("CM file release had no completed step")?;
                        ensure!(expected == grant, "CM file release did not match the step");
                        let settled = admitted && control.grant_admitted(grant)
                            && (disposition == Disposition::Flushed || kind == ResultKind::None);
                        if let Some(audit) = jobs.settle(grant, disposition, settled, settlement) {
                            ui.ui_handler.file_transfer_log(audit.action, &audit.data);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
