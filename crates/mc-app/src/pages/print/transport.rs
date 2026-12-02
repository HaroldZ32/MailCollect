use std::path::PathBuf;

use mc_shared::print::SubmitPrint;

use super::*;

const MAX_PDF_BYTES: usize = 64 * 1024 * 1024;

impl PrintPage {
    pub(super) fn change_page(&mut self, index: usize) -> Task<Message> {
        let Preview::Ready(loaded) = &self.active else {
            return Task::none();
        };
        if self.page_loading || index >= loaded.raster.pages || self.page == index {
            return Task::none();
        }
        self.page_loading = true;
        let revision = self.revision;
        Task::perform(raster(Arc::clone(&loaded.bytes), index), move |result| {
            Message::PageReady(revision, index, result)
        })
    }

    pub(super) fn export(&mut self) -> Task<Message> {
        let (Some(client), Some(target)) = (self.client.clone(), self.target.clone()) else {
            return Task::none();
        };
        if self.export_pending || !matches!(self.active, Preview::Ready(_)) {
            return Task::none();
        }
        let path = PathBuf::from(self.path.trim());
        if !path.is_absolute() || path.file_name().is_none() {
            self.notice = Some(Err("请输入包含文件名的绝对 PDF 路径。".into()));
            return Task::none();
        }
        self.export_pending = true;
        let revision = self.revision;
        Task::perform(
            async move {
                let bytes = client
                    .post_bounded_pdf("/api/export/pdf", &target, MAX_PDF_BYTES)
                    .await
                    .map_err(|error| error.to_string())?;
                crate::pages::reader::save_bytes(&path, &bytes)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(path)
            },
            move |result| Message::Exported(revision, result),
        )
    }

    pub(super) fn submit(&mut self) -> Task<Message> {
        let (Some(client), Some(target), Some(queue)) = (
            self.client.clone(),
            self.target.clone(),
            self.selected.clone(),
        ) else {
            return Task::none();
        };
        if !matches!(self.delivery, Delivery::Ready) || !matches!(self.active, Preview::Ready(_)) {
            return Task::none();
        }
        let Ok(copies) = self.copies.trim().parse::<u32>() else {
            self.notice = Some(Err("请输入 1–10 份".into()));
            return Task::none();
        };
        if !(1..=10).contains(&copies) {
            self.notice = Some(Err("请输入 1–10 份".into()));
            return Task::none();
        }
        let request_id = self
            .request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        let request = SubmitPrint {
            document: target.document,
            printer_id: queue.id,
            copies,
            request_id,
        };
        self.delivery = Delivery::Sending;
        self.notice = None;
        let revision = self.revision;
        Task::perform(
            async move { client.post_json("/api/print", &request).await },
            move |result| Message::Submitted(revision, result),
        )
    }
}

pub(super) async fn preview(client: ApiClient, target: PrintInput) -> Result<Loaded, String> {
    let bytes = client
        .post_bounded_pdf("/api/print/preview", &target, MAX_PDF_BYTES)
        .await
        .map_err(|error| error.to_string())?;
    raster(Arc::new(bytes), 0).await
}

async fn raster(bytes: Arc<Vec<u8>>, index: usize) -> Result<Loaded, String> {
    tokio::task::spawn_blocking(move || {
        let raster = print::page(Arc::clone(&bytes), index).map_err(|error| error.to_string())?;
        Ok(Loaded { bytes, raster })
    })
    .await
    .map_err(|_| "无法显示 PDF 页面".to_owned())?
}
