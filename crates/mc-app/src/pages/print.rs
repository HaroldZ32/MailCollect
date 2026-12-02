//! Native controls for the selected document's server-generated PDF.

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod system;
mod transport;
mod view;

use std::sync::Arc;

use iced::Task;
use mc_shared::print::{PrintDocument, PrintInput, PrintJob, Printers};

use crate::{
    net::{ApiClient, NetError},
    print::{self, Raster},
};

use self::transport::preview;

#[derive(Clone, Debug)]
pub enum Message {
    Back,
    Reload,
    PrintersLoaded(u64, Result<Printers, NetError>),
    Opened(u64, Result<Loaded, String>),
    Page(usize),
    PageReady(u64, usize, Result<Loaded, String>),
    SelectPrinter(Queue),
    Copies(String),
    Path(String),
    Export,
    Exported(u64, Result<std::path::PathBuf, String>),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    OpenSystemPdf,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    SystemPdfOpened(u64, Result<(), String>),
    Print,
    Submitted(u64, Result<PrintJob, NetError>),
    NewRequest,
}

#[derive(Clone)]
pub struct Loaded {
    bytes: Arc<Vec<u8>>,
    raster: Raster,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Loaded")
            .field("bytes", &self.bytes.len())
            .field("pages", &self.raster.pages)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queue {
    id: String,
    name: String,
}
impl std::fmt::Display for Queue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.name)
    }
}

#[derive(Default)]
enum Preview {
    #[default]
    Empty,
    Loading,
    Ready(Loaded),
    Failed(String),
}

#[derive(Default)]
enum Delivery {
    #[default]
    Ready,
    Sending,
    Accepted(String),
    ReviewQueue(String),
}

pub struct PrintPage {
    client: Option<ApiClient>,
    target: Option<PrintInput>,
    revision: u64,
    label: String,
    active: Preview,
    page: usize,
    page_loading: bool,
    printers: Vec<Queue>,
    selected: Option<Queue>,
    copies: String,
    path: String,
    export_pending: bool,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    saved_pdf: Option<std::path::PathBuf>,
    request_id: Option<String>,
    delivery: Delivery,
    notice: Option<Result<String, String>>,
    back: crate::app::Page,
}

impl PrintPage {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            target: None,
            revision: 0,
            label: String::new(),
            active: Preview::default(),
            page: 0,
            page_loading: false,
            printers: Vec::new(),
            selected: None,
            copies: "1".into(),
            path: String::new(),
            export_pending: false,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            saved_pdf: None,
            request_id: None,
            delivery: Delivery::default(),
            notice: None,
            back: crate::app::Page::Inbox,
        }
    }

    pub fn open(
        &mut self,
        document: PrintDocument,
        label: String,
        back: crate::app::Page,
    ) -> Task<Message> {
        let revision = self.revision.wrapping_add(1);
        *self = Self::new(self.client.clone());
        self.revision = revision;
        self.target = Some(PrintInput { document });
        self.label = label;
        self.back = back;
        self.reload()
    }

    pub fn back(&self) -> crate::app::Page {
        self.back
    }

    fn reload(&mut self) -> Task<Message> {
        if matches!(self.active, Preview::Loading)
            || matches!(self.delivery, Delivery::Sending)
            || self.export_pending
        {
            return Task::none();
        }
        let (Some(client), Some(target)) = (self.client.clone(), self.target.clone()) else {
            return Task::none();
        };
        self.active = Preview::Loading;
        self.page_loading = false;
        self.revision = self.revision.wrapping_add(1);
        self.page = 0;
        let revision = self.revision;
        Task::batch([
            Task::perform(preview(client.clone(), target), move |result| {
                Message::Opened(revision, result)
            }),
            Task::perform(
                async move { client.get_json("/api/print/printers").await },
                move |result| Message::PrintersLoaded(revision, result),
            ),
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Reload => return self.reload(),
            Message::Opened(revision, result) if self.revision == revision => {
                self.active = result.map_or_else(Preview::Failed, Preview::Ready);
            }
            Message::PrintersLoaded(revision, Ok(list)) if self.revision == revision => {
                let old = self.selected.as_ref().map(|queue| queue.id.clone());
                let default = list
                    .items
                    .iter()
                    .find(|item| item.is_default)
                    .map(|item| item.id.clone());
                self.printers = list
                    .items
                    .into_iter()
                    .map(|item| Queue {
                        id: item.id,
                        name: item.name,
                    })
                    .collect();
                self.selected = old
                    .or(default)
                    .and_then(|id| self.printers.iter().find(|item| item.id == id).cloned());
            }
            Message::PrintersLoaded(revision, Err(error)) if self.revision == revision => {
                self.printers.clear();
                self.selected = None;
                self.notice = Some(Err(error.to_string()));
            }
            Message::SelectPrinter(queue) if matches!(self.delivery, Delivery::Ready) => {
                self.selected = Some(queue);
                self.request_id = None;
            }
            Message::Copies(value) if matches!(self.delivery, Delivery::Ready) => {
                self.copies = value;
                self.request_id = None;
            }
            Message::Page(index) => return self.change_page(index),
            Message::PageReady(revision, index, result) if self.revision == revision => {
                self.page_loading = false;
                match result {
                    Ok(loaded) => {
                        self.active = Preview::Ready(loaded);
                        self.page = index;
                    }
                    Err(error) => self.notice = Some(Err(error)),
                }
            }
            Message::Path(path) => self.path = path,
            Message::Export => return self.export(),
            Message::Exported(revision, result) if self.revision == revision => {
                self.export_pending = false;
                self.notice = Some(result.map(|_saved| {
                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                    {
                        self.saved_pdf = Some(_saved);
                    }
                    "PDF 已保存。".into()
                }));
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Message::OpenSystemPdf => {
                if let Some(path) = self.saved_pdf.clone() {
                    let revision = self.revision;
                    return Task::perform(system::open_pdf(path), move |result| {
                        Message::SystemPdfOpened(revision, result)
                    });
                }
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Message::SystemPdfOpened(revision, result) if revision == self.revision => {
                self.notice =
                    Some(result.map(|()| "已请求系统打开 PDF，请在阅读器中确认打印。".into()));
            }
            Message::Print => return self.submit(),
            Message::Submitted(revision, result) if self.revision == revision => match result {
                Ok(job) => self.delivery = Delivery::Accepted(job.job_id),
                Err(error)
                    if error
                        .status()
                        .is_none_or(|status| status == 502 || status == 500) =>
                {
                    self.delivery = Delivery::ReviewQueue(error.to_string());
                }
                Err(error) => {
                    self.delivery = Delivery::Ready;
                    self.notice = Some(Err(error.to_string()));
                }
            },
            Message::NewRequest
                if matches!(
                    self.delivery,
                    Delivery::Accepted(_) | Delivery::ReviewQueue(_)
                ) =>
            {
                self.delivery = Delivery::Ready;
                self.request_id = None;
                self.notice = None;
            }
            _ => {}
        }
        Task::none()
    }
}
