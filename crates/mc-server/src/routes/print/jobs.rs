use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use mc_print::{Copies, Cups};
use mc_shared::print::{PrintJob, SubmitPrint};
use tokio::{
    sync::{Semaphore, watch},
    time::Instant,
};

use crate::{error::ApiError, state::AppState};

use super::{conflict, invalid, print_error, render};

type ResultOfJob = Result<PrintJob, ApiError>;
const TTL: Duration = Duration::from_secs(600);
const SWEEP: Duration = Duration::from_secs(15);
const MAX_RECORDS: usize = 1024;

pub(crate) struct PrintService {
    pub(super) cups: Option<Cups>,
    pub(super) render_slots: Arc<Semaphore>,
    ledger: Mutex<HashMap<String, Record>>,
    sweeping: AtomicBool,
}

impl Default for PrintService {
    fn default() -> Self {
        Self {
            cups: configure_cups(),
            render_slots: Arc::new(Semaphore::new(2)),
            ledger: Mutex::default(),
            sweeping: AtomicBool::new(false),
        }
    }
}

fn configure_cups() -> Option<Cups> {
    #[cfg(target_os = "linux")]
    if let Some(socket) = std::env::var_os("MC_CUPS_SOCKET") {
        return Cups::with_local_socket(std::path::Path::new(&socket)).ok();
    }
    Some(Cups::default())
}

struct Record {
    request: SubmitPrint,
    result: watch::Receiver<Option<ResultOfJob>>,
    last_used: Instant,
}

type Completion = watch::Sender<Option<ResultOfJob>>;

impl PrintService {
    pub(super) async fn submit(
        self: &Arc<Self>,
        state: &AppState,
        request: SubmitPrint,
    ) -> ResultOfJob {
        super::valid_id(&request.request_id)?;
        super::valid_id(&request.printer_id)?;
        let copies = Copies::try_from(request.copies).map_err(print_error)?;
        self.ensure_sweeper();
        let (mut result, completion) = self.reserve(&request)?;
        if let Some(completion) = completion {
            let state = state.clone();
            let service = Arc::clone(self);
            // The queue acceptance may outlive the client's HTTP connection.
            let _submission = tokio::spawn(async move {
                let result = send(&service, &state, &request, copies).await;
                service.complete(&request.request_id, completion, result);
            });
        }
        loop {
            if let Some(finished) = result.borrow_and_update().as_ref() {
                return finished.clone();
            }
            result
                .changed()
                .await
                .map_err(|_| print_error(mc_print::PrintError::UnknownOutcome))?;
        }
    }

    fn reserve(
        &self,
        request: &SubmitPrint,
    ) -> Result<(watch::Receiver<Option<ResultOfJob>>, Option<Completion>), ApiError> {
        let mut entries = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        entries.retain(|_, record| record.keep(now));
        if let Some(existing) = entries.get_mut(&request.request_id) {
            if existing.request != *request {
                return Err(conflict("打印请求标识已用于另一份内容"));
            }
            existing.last_used = Instant::now();
            return Ok((existing.result.clone(), None));
        }
        if entries.len() >= MAX_RECORDS {
            return Err(conflict("打印请求过多，请稍后重试"));
        }
        let (send, receive) = watch::channel(None);
        entries.insert(
            request.request_id.clone(),
            Record {
                request: request.clone(),
                result: receive.clone(),
                last_used: Instant::now(),
            },
        );
        Ok((receive, Some(send)))
    }

    fn complete(&self, id: &str, completion: Completion, result: ResultOfJob) {
        let mut entries = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &result {
            Ok(_) => {
                if let Some(record) = entries.get_mut(id) {
                    record.last_used = Instant::now();
                }
            }
            // Keep unknown outcomes reserved, preventing an accidental second job.
            Err(error) if error.status() == axum::http::StatusCode::BAD_GATEWAY => {
                if let Some(record) = entries.get_mut(id) {
                    record.last_used = Instant::now();
                }
            }
            Err(_) => {
                entries.remove(id);
            }
        }
        completion.send_replace(Some(result));
    }

    fn ensure_sweeper(self: &Arc<Self>) {
        if self.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let _sweep = tokio::spawn(async move {
            loop {
                tokio::time::sleep(SWEEP).await;
                let Some(service) = weak.upgrade() else {
                    break;
                };
                let now = Instant::now();
                service
                    .ledger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .retain(|_, record| record.keep(now));
            }
        });
    }
}

impl Record {
    fn keep(&self, now: Instant) -> bool {
        // A normally executing submission retains its sender until completion.
        now.duration_since(self.last_used) < TTL
            || (self.result.borrow().is_none() && self.result.has_changed().is_ok())
    }
}

async fn send(
    service: &PrintService,
    state: &AppState,
    request: &SubmitPrint,
    copies: Copies,
) -> ResultOfJob {
    if request.printer_id.starts_with('-') || request.printer_id.chars().any(char::is_whitespace) {
        return Err(invalid("打印机标识不合法"));
    }
    let pdf = render(state, &request.document).await?;
    let cups = service
        .cups
        .as_ref()
        .ok_or_else(|| print_error(mc_print::PrintError::Unavailable))?;
    let job = cups
        .submit(&request.printer_id, copies, &pdf)
        .await
        .map_err(print_error)?;
    Ok(PrintJob {
        job_id: job.as_str().to_owned(),
    })
}
