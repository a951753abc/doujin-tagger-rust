//! In-process 服務組裝：startup settings、recovery、背景 worker 與 HTTP server 的單一進入點。

use std::error::Error;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use doujin_app::duplicates::{DUPLICATE_WORKER_COUNT, DuplicateFingerprintRequest};
use doujin_app::external_search::{
    ExternalMetadataProvider, ExternalSearchProviderError, ExternalSearchProviderIssue,
    ExternalSearchProviderResponse, ExternalSearchRequest, ExternalSearchStartOutcome,
};
use doujin_app::{
    ApplicationResult, ApplicationService, ApplicationSettingsOverrides, ThumbnailApplyOutcome,
    ThumbnailRequestObservation,
};
use doujin_files::RecycleBin;
use doujin_provider_dlsite::DlsiteExactProvider;
use doujin_provider_ehentai::EhentaiProvider;
use doujin_storage::CatalogRepository;
use doujin_storage::settings::StoredApplicationSettings;
use doujin_storage::thumbnails::DEFAULT_THUMBNAIL_PRIORITY;
use doujin_thumbnails::{
    ThumbnailConfig, ThumbnailGenerationRequest, calculate_source_content_fingerprint,
    generate_thumbnail,
};
use serde::Deserialize;

use crate::instance::{ServiceInstanceConfig, ServiceInstanceGuard};
use crate::{
    EhentaiHttpServices, SharedApplication, bind_loopback,
    serve_shared_with_shutdown_and_instance_and_ehentai, share_application,
};

const WORKER_POLL_INTERVAL: Duration = Duration::from_secs(1);
const THUMBNAIL_WORKER_COUNT: usize = 2;
const EXTERNAL_WORKER_ABORTED: &str = "external search worker 非預期中止";
const THUMBNAIL_WORKER_ABORTED: &str = "thumbnail worker 非預期中止";
const DUPLICATE_WORKER_ABORTED: &str = "duplicate fingerprint worker 非預期中止";
const THUMBNAIL_RECONCILE_ABORTED: &str = "thumbnail 設定檢查非預期中止";
const APPLICATION_UNAVAILABLE: &str = "無法取得 application service";

/// 已啟動的背景 worker 與它非預期中止時要回報的說明。
type Workers = Vec<(&'static str, thread::JoinHandle<()>)>;

/// 啟動一次服務所需的顯式參數；CLI、環境變數與工作目錄的解析都留在呼叫端。
pub struct ServiceOptions {
    /// catalog 資料庫路徑，同時決定 thumbnail cache 的預設位置。
    pub database: PathBuf,
    /// loopback 綁定 port；`0` 代表交由作業系統挑選。
    pub port: u16,
    /// `config.json` 的完整路徑；檔案不存在時使用內建預設值。
    pub config_path: PathBuf,
    /// instance metadata 與 service lock 設定；`None` 代表不發布 metadata、不搶 lock。
    pub instance: Option<ServiceInstanceConfig>,
}

/// 在呼叫端的 process 內啟動整套服務，直到 `shutdown` 完成且所有 worker 收尾為止。
///
/// 呼叫契約：
/// - 這是 async fn，內部**不**建立 runtime；呼叫端必須提供 tokio runtime（`#[tokio::main]`、
///   `Runtime::block_on` 或 `tokio::spawn` 皆可）。
/// - `on_ready` 在實際綁定完成之後、開始接受請求之前呼叫一次，參數是實際綁定的位址
///   （`port` 為 0 時就是作業系統挑到的 port）。所有可能失敗的初始化都在它之前完成，
///   因此 `on_ready` 一旦被呼叫，服務必定進入 serve；反過來說，`on_ready` 沒被呼叫就
///   回傳，代表啟動失敗。
/// - 背景 worker 執行緒由本函式建立；`shutdown` 完成後會先要求 worker 停止，等 HTTP
///   graceful shutdown 與所有 worker join 完成才回傳。回傳 `Ok(())` 表示正常收工，
///   `Err` 表示啟動失敗、serve 失敗或 worker 非預期中止。
/// - 綁定僅限 loopback，語意與 [`bind_loopback`] 相同。
pub async fn run_service<F, N>(
    options: ServiceOptions,
    on_ready: N,
    shutdown: F,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    F: Future<Output = ()> + Send + 'static,
    N: FnOnce(SocketAddr),
{
    let ServiceOptions {
        database,
        port,
        config_path,
        instance,
    } = options;

    let instance = instance
        .map(ServiceInstanceGuard::from_config)
        .transpose()?;
    let instance_id = instance
        .as_ref()
        .map(|instance| instance.instance_id().to_owned());
    let repository = CatalogRepository::open(&database)?;
    let file_config = load_file_config(&config_path)?;
    let environment = EnvironmentSettings::read()?;
    let resolved = resolve_startup_settings(
        &database,
        config_path.parent().unwrap_or_else(|| Path::new(".")),
        file_config,
        repository.stored_application_settings()?,
        environment,
    )?;
    let mut application = ApplicationService::with_system_services_and_overrides(
        repository,
        resolved.reader_path,
        resolved.thumbnail_config,
        resolved.overrides,
    );
    let file_recovery = application.recover_pending_file_operations()?;
    if !file_recovery.items.is_empty() {
        println!(
            "已檢查 {} 筆 pending file operations：{} 成功、{} 失敗、{} 待人工復原",
            file_recovery.items.len(),
            file_recovery.succeeded(),
            file_recovery.failed(),
            file_recovery.pending_recovery()
        );
    }
    let recovered = application.recover_interrupted_external_search_jobs()?;
    if recovered > 0 {
        println!("已回復 {recovered} 筆中斷的 external search jobs");
    }
    let recovered_thumbnails = application.recover_interrupted_thumbnails()?;
    if recovered_thumbnails > 0 {
        println!("已回復 {recovered_thumbnails} 筆中斷的 thumbnail jobs");
    }
    let recovered_duplicates = application.recover_interrupted_duplicate_scan_items()?;
    if recovered_duplicates > 0 {
        println!("已回復 {recovered_duplicates} 筆中斷的 duplicate fingerprint items");
    }
    let recovered_exports = application.recover_interrupted_exports()?;
    if recovered_exports > 0 {
        println!("已標記 {recovered_exports} 筆中斷的 export jobs 為失敗並清理 partial");
    }
    match application.backfill_collection_sizes() {
        Ok(filled) if filled > 0 => println!("已補齊 {filled} 筆收藏的檔案大小"),
        Ok(_) => {}
        Err(error) => eprintln!("無法補齊既有收藏的檔案大小：{error}"),
    }
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = bind_loopback(address).await?;
    let local_address = listener.local_addr()?;
    if let Some(instance) = instance.as_ref() {
        instance.publish(&database, local_address)?;
    }
    let application = share_application(application);
    let ehentai = EhentaiHttpServices::production(Arc::clone(&application))
        .await
        .map_err(|message| -> Box<dyn Error + Send + Sync> { message.into() })?;
    let metadata_cookie_store = ehentai.cookie_store();
    // reqwest's blocking client owns a small internal runtime. Building it on
    // Tokio's async worker can panic when that runtime is dropped, so create it
    // on the same kind of blocking thread that will ultimately own it.
    let primary = tokio::task::spawn_blocking(move || {
        EhentaiProvider::production_with_cookie_store(metadata_cookie_store)
    })
    .await??;
    let fallback = tokio::task::spawn_blocking(DlsiteExactProvider::production).await??;
    let provider = MetadataProviderChain { primary, fallback };

    let stopping = Arc::new(AtomicBool::new(false));
    // worker spawn 是最後一個可能失敗的步驟；中途失敗要先停掉已啟動的 worker，
    // 不能留下 detached 執行緒，也不能讓 on_ready 在啟動失敗時被呼叫。
    let mut workers = Workers::new();
    if let Err(error) = spawn_workers(&application, &stopping, provider, &mut workers) {
        let _ = stop_workers(&stopping, workers);
        return Err(error);
    }
    on_ready(local_address);
    // 既有 thumbnail 的設定／來源檢查要逐筆讀取來源檔，外接硬碟喚醒時可能很久，
    // 因此放在 ready 之後的背景執行緒，與其他 worker 一起由 stop_workers 收尾。
    // 檢查本身是 best-effort，spawn 失敗只回報，不讓已 ready 的服務中止。
    let reconcile_application = Arc::clone(&application);
    let reconcile_stopping = Arc::clone(&stopping);
    match thread::Builder::new()
        .name("thumbnail-reconcile".to_owned())
        .spawn(move || run_thumbnail_reconcile(reconcile_application, reconcile_stopping))
    {
        Ok(worker) => workers.push((THUMBNAIL_RECONCILE_ABORTED, worker)),
        Err(error) => eprintln!("無法完整檢查既有 thumbnail 狀態：{error}"),
    }

    let shutdown_stopping = Arc::clone(&stopping);
    let serve_result = serve_shared_with_shutdown_and_instance_and_ehentai(
        listener,
        application,
        instance_id,
        ehentai,
        async move {
            shutdown.await;
            shutdown_stopping.store(true, Ordering::Release);
        },
    )
    .await;
    stop_workers(&stopping, workers)?;
    serve_result?;
    Ok(())
}

/// 啟動所有背景 worker；任何一個 spawn 失敗就直接回報，已啟動的留在 `workers` 交給呼叫端收尾。
fn spawn_workers<R, P>(
    application: &SharedApplication<R>,
    stopping: &Arc<AtomicBool>,
    provider: P,
    workers: &mut Workers,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    R: RecycleBin + Send + 'static,
    P: ExternalMetadataProvider + Send + 'static,
{
    let worker_application = Arc::clone(application);
    let worker_stopping = Arc::clone(stopping);
    workers.push((
        EXTERNAL_WORKER_ABORTED,
        thread::Builder::new()
            .name("external-search-worker".to_owned())
            .spawn(move || {
                run_external_search_worker(worker_application, provider, worker_stopping)
            })?,
    ));
    for worker_index in 0..THUMBNAIL_WORKER_COUNT {
        let thumbnail_application = Arc::clone(application);
        let thumbnail_stopping = Arc::clone(stopping);
        workers.push((
            THUMBNAIL_WORKER_ABORTED,
            thread::Builder::new()
                .name(format!("thumbnail-worker-{}", worker_index + 1))
                .spawn(move || run_thumbnail_worker(thumbnail_application, thumbnail_stopping))?,
        ));
    }
    for worker_index in 0..DUPLICATE_WORKER_COUNT {
        let duplicate_application = Arc::clone(application);
        let duplicate_stopping = Arc::clone(stopping);
        workers.push((
            DUPLICATE_WORKER_ABORTED,
            thread::Builder::new()
                .name(format!("duplicate-worker-{}", worker_index + 1))
                .spawn(move || run_duplicate_worker(duplicate_application, duplicate_stopping))?,
        ));
    }
    Ok(())
}

/// 要求所有 worker 停止並等它們收工；回報第一個非預期中止的 worker。
fn stop_workers(
    stopping: &AtomicBool,
    workers: Workers,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    stopping.store(true, Ordering::Release);
    let mut aborted = None;
    for (description, worker) in workers {
        if worker.join().is_err() {
            aborted = aborted.or(Some(description));
        }
    }
    match aborted {
        Some(description) => Err(description.into()),
        None => Ok(()),
    }
}

struct MetadataProviderChain<P, F> {
    primary: P,
    fallback: F,
}

impl<P, F> ExternalMetadataProvider for MetadataProviderChain<P, F>
where
    P: ExternalMetadataProvider,
    F: ExternalMetadataProvider,
{
    fn search(
        &self,
        request: &ExternalSearchRequest,
    ) -> Result<ExternalSearchProviderResponse, ExternalSearchProviderError> {
        match self.primary.search(request) {
            Ok(mut primary) => {
                let missing_fields = request
                    .fields
                    .iter()
                    .copied()
                    .filter(|field| {
                        !primary
                            .candidates
                            .iter()
                            .any(|candidate| candidate.field == *field)
                    })
                    .collect::<Vec<_>>();
                if missing_fields.is_empty() {
                    return Ok(primary);
                }
                let mut fallback_request = request.clone();
                fallback_request.fields = missing_fields;
                match self.fallback.search(&fallback_request) {
                    Ok(mut fallback) => {
                        primary.candidates.append(&mut fallback.candidates);
                        primary.tags.append(&mut fallback.tags);
                        primary.issues.append(&mut fallback.issues);
                    }
                    Err(error)
                        if matches!(
                            error.kind,
                            doujin_storage::jobs::ExternalSearchErrorKind::NoMatch
                                | doujin_storage::jobs::ExternalSearchErrorKind::Unsupported
                        ) => {}
                    Err(error) => primary.issues.push(provider_issue(error)),
                }
                Ok(primary)
            }
            Err(primary_error) => match self.fallback.search(request) {
                Ok(mut fallback)
                    if !matches!(
                        primary_error.kind,
                        doujin_storage::jobs::ExternalSearchErrorKind::NoMatch
                            | doujin_storage::jobs::ExternalSearchErrorKind::Unsupported
                    ) =>
                {
                    fallback.issues.push(provider_issue(primary_error));
                    Ok(fallback)
                }
                Ok(fallback) => Ok(fallback),
                Err(fallback_error) => Err(combine_provider_errors(primary_error, fallback_error)),
            },
        }
    }
}

fn combine_provider_errors(
    primary: ExternalSearchProviderError,
    fallback: ExternalSearchProviderError,
) -> ExternalSearchProviderError {
    let kind = if provider_error_priority(fallback.kind) > provider_error_priority(primary.kind) {
        fallback.kind
    } else {
        primary.kind
    };
    ExternalSearchProviderError {
        kind,
        message: format!(
            "E-Hentai：{}；DLsite fallback：{}",
            primary.message, fallback.message
        ),
    }
}

fn provider_error_priority(kind: doujin_storage::jobs::ExternalSearchErrorKind) -> u8 {
    if kind.retry_delay_seconds(1).is_some() {
        return 3;
    }
    match kind {
        doujin_storage::jobs::ExternalSearchErrorKind::InvalidResponse => 2,
        doujin_storage::jobs::ExternalSearchErrorKind::NoMatch => 1,
        doujin_storage::jobs::ExternalSearchErrorKind::Unsupported => 0,
        _ => 3,
    }
}

fn provider_issue(error: ExternalSearchProviderError) -> ExternalSearchProviderIssue {
    ExternalSearchProviderIssue {
        field: None,
        kind: error.kind,
        message: error.message,
    }
}

fn run_duplicate_worker<R>(application: SharedApplication<R>, stopping: Arc<AtomicBool>)
where
    R: RecycleBin + Send + 'static,
{
    while !stopping.load(Ordering::Acquire) {
        let request = match application.lock() {
            Ok(mut application) => match application.claim_duplicate_fingerprint() {
                Ok(request) => request,
                Err(error) => {
                    eprintln!("duplicate worker 無法領取工作：{error}");
                    None
                }
            },
            Err(_) => {
                eprintln!("duplicate worker 無法取得 application service");
                return;
            }
        };
        let Some(request) = request else {
            thread::sleep(WORKER_POLL_INTERVAL);
            continue;
        };
        finish_duplicate_request(&application, request);
    }
}

fn finish_duplicate_request<R>(
    application: &SharedApplication<R>,
    request: DuplicateFingerprintRequest,
) where
    R: RecycleBin,
{
    // Intentionally outside the application mutex: hashing and ZIP streaming can
    // take seconds without blocking interactive API calls.
    let result = calculate_source_content_fingerprint(&request.source_path);
    match application.lock() {
        Ok(mut application) => {
            if let Err(error) = application.finish_duplicate_fingerprint(&request, result) {
                eprintln!(
                    "duplicate fingerprint {}/{} 無法寫回：{error}",
                    request.job_id, request.collection_id
                );
            }
        }
        Err(_) => eprintln!("duplicate worker 無法取得 application service"),
    }
}

fn run_thumbnail_worker<R>(application: SharedApplication<R>, stopping: Arc<AtomicBool>)
where
    R: RecycleBin + Send + 'static,
{
    while !stopping.load(Ordering::Acquire) {
        let job = match application.lock() {
            Ok(mut application) => match claim_next_queued_thumbnail(&mut application) {
                Ok(job) => job,
                Err(error) => {
                    eprintln!("thumbnail worker 無法領取工作：{error}");
                    None
                }
            },
            Err(_) => {
                eprintln!("thumbnail worker 無法取得 application service");
                return;
            }
        };
        let Some((collection_id, request)) = job else {
            thread::sleep(WORKER_POLL_INTERVAL);
            continue;
        };
        let result = generate_thumbnail(&request);
        match application.lock() {
            Ok(mut application) => {
                if let Err(error) = application.finish_thumbnail_generation(collection_id, result) {
                    eprintln!("thumbnail {collection_id} 無法寫回：{error}");
                }
            }
            Err(_) => {
                eprintln!("thumbnail worker 無法取得 application service");
                return;
            }
        }
    }
}

fn claim_next_queued_thumbnail<R>(
    application: &mut ApplicationService<R>,
) -> ApplicationResult<Option<(i64, ThumbnailGenerationRequest)>>
where
    R: RecycleBin,
{
    let Some(due) = application
        .due_thumbnails_with_min_priority(1, DEFAULT_THUMBNAIL_PRIORITY)?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let collection_id = due.collection_id;
    let request = application.start_thumbnail_generation(collection_id)?;
    Ok(Some((collection_id, request)))
}

fn run_thumbnail_reconcile<R>(application: SharedApplication<R>, stopping: Arc<AtomicBool>)
where
    R: RecycleBin + Send + 'static,
{
    match reconcile_existing_thumbnails(&application, &stopping) {
        Ok(enqueued) if enqueued > 0 => {
            println!("thumbnail 設定或來源變更，已重新排程 {enqueued} 筆既有工作");
        }
        Ok(_) => {}
        Err(error) => eprintln!("無法完整檢查既有 thumbnail 狀態：{error}"),
    }
}

/// 單筆寫回時發現輸入已變、以新輸入重新 observe 的寫回次數上限；達上限該筆當作失敗略過。
const THUMBNAIL_RECONCILE_MAX_ATTEMPTS: usize = 3;

/// 單筆檢查結果：`Ok` 為是否重新排程；`Err` 為該筆無法檢查，略過並繼續下一筆。
type ThumbnailReconcileItem = Result<bool, Box<dyn Error + Send + Sync>>;

/// 逐筆檢查既有 thumbnail 的來源、設定與 cache，有變動的重新排程；回傳重新排程筆數。
///
/// 每筆之前檢查 `stopping`，shutdown 時提早結束。單筆無法檢查（來源讀取失敗、收藏已非
/// active、輸入持續變動）時略過該筆，結束時回報略過筆數；無法取得 application mutex
/// 或讀取 ID 清單失敗時整批停止。
fn reconcile_existing_thumbnails<R>(
    application: &SharedApplication<R>,
    stopping: &AtomicBool,
) -> Result<usize, Box<dyn Error + Send + Sync>>
where
    R: RecycleBin,
{
    let collection_ids = {
        let application = application.lock().map_err(|_| APPLICATION_UNAVAILABLE)?;
        application.repository().thumbnail_collection_ids()?
    };
    let mut enqueued = 0;
    let mut skipped = 0;
    let mut first_skip = None;
    for collection_id in collection_ids {
        if stopping.load(Ordering::Acquire) {
            break;
        }
        let input = {
            let application = application.lock().map_err(|_| APPLICATION_UNAVAILABLE)?;
            application.thumbnail_request_input(collection_id)
        };
        let item = match input {
            // Intentionally outside the application mutex: stat and directory listing
            // on a sleeping external drive can take seconds.
            Ok(input) => match input.observe() {
                Ok(observation) => write_back_thumbnail(application, observation)?,
                Err(error) => Err(error.into()),
            },
            Err(error) => Err(error.into()),
        };
        match item {
            Ok(true) => enqueued += 1,
            Ok(false) => {}
            Err(error) => {
                skipped += 1;
                first_skip.get_or_insert_with(|| format!("收藏 {collection_id}：{error}"));
            }
        }
    }
    if let Some(first_skip) = first_skip {
        eprintln!("thumbnail 狀態檢查略過 {skipped} 筆無法檢查的收藏，第一筆：{first_skip}");
    }
    Ok(enqueued)
}

/// 持鎖寫回一筆鎖外取得的 observation。寫回時該筆輸入已變，就放鎖以新輸入重新 observe
/// 後再寫回，最多 [`THUMBNAIL_RECONCILE_MAX_ATTEMPTS`] 次。外層 `Err` 只有無法取得
/// application mutex。
fn write_back_thumbnail<R>(
    application: &SharedApplication<R>,
    mut observation: ThumbnailRequestObservation,
) -> Result<ThumbnailReconcileItem, Box<dyn Error + Send + Sync>>
where
    R: RecycleBin,
{
    for attempt in 1..=THUMBNAIL_RECONCILE_MAX_ATTEMPTS {
        let applied = {
            let mut application = application.lock().map_err(|_| APPLICATION_UNAVAILABLE)?;
            application.apply_thumbnail_request(&observation, DEFAULT_THUMBNAIL_PRIORITY)
        };
        let current = match applied {
            Ok(ThumbnailApplyOutcome::Applied(outcome)) => return Ok(Ok(outcome.enqueued)),
            Ok(ThumbnailApplyOutcome::InputChanged(current)) => current,
            Err(error) => return Ok(Err(error.into())),
        };
        if attempt == THUMBNAIL_RECONCILE_MAX_ATTEMPTS {
            break;
        }
        // Outside the application mutex, same as the first observation.
        observation = match current.observe() {
            Ok(observation) => observation,
            Err(error) => return Ok(Err(error.into())),
        };
    }
    Ok(Err(format!(
        "檢查期間輸入持續變動，已嘗試 {THUMBNAIL_RECONCILE_MAX_ATTEMPTS} 次"
    )
    .into()))
}

#[derive(Debug, Default, Deserialize)]
struct FileSettings {
    viewer_path: Option<PathBuf>,
    thumb_dir: Option<PathBuf>,
    thumb_size: Option<String>,
    thumb_quality: Option<u8>,
}

#[derive(Debug, Default)]
struct EnvironmentSettings {
    reader_path: Option<PathBuf>,
    thumbnail_dir: Option<PathBuf>,
    thumbnail_size: Option<String>,
    thumbnail_quality: Option<String>,
}

impl EnvironmentSettings {
    fn read() -> Result<Self, std::env::VarError> {
        Ok(Self {
            reader_path: std::env::var_os("DOUJIN_READER_PATH")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            thumbnail_dir: std::env::var_os("DOUJIN_THUMB_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            thumbnail_size: optional_environment_text("DOUJIN_THUMB_SIZE")?,
            thumbnail_quality: optional_environment_text("DOUJIN_THUMB_QUALITY")?,
        })
    }
}

struct ResolvedStartupSettings {
    reader_path: Option<PathBuf>,
    thumbnail_config: ThumbnailConfig,
    overrides: ApplicationSettingsOverrides,
}

fn load_file_config(path: &Path) -> Result<FileSettings, Box<dyn Error + Send + Sync>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileSettings::default()),
        Err(error) => Err(error.into()),
    }
}

fn resolve_startup_settings(
    database: &Path,
    config_directory: &Path,
    file: FileSettings,
    stored: Option<StoredApplicationSettings>,
    environment: EnvironmentSettings,
) -> Result<ResolvedStartupSettings, Box<dyn Error + Send + Sync>> {
    let default_cache_dir = {
        let filename = database
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("doujin.db");
        database
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{filename}.thumbnails"))
    };
    let file_reader = file
        .viewer_path
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| resolve_config_path(config_directory, path));
    let file_cache_dir = file
        .thumb_dir
        .map(|path| resolve_config_path(config_directory, path));
    let file_size = file
        .thumb_size
        .as_deref()
        .map(parse_thumbnail_size)
        .transpose()?;
    let stored_reader = stored
        .as_ref()
        .and_then(|settings| settings.reader_path.clone());
    let stored_size = stored
        .as_ref()
        .map(|settings| (settings.thumbnail_width, settings.thumbnail_height));
    let stored_quality = stored.as_ref().map(|settings| settings.thumbnail_quality);
    let environment_size = environment
        .thumbnail_size
        .as_deref()
        .map(parse_thumbnail_size)
        .transpose()?;
    let environment_quality = environment
        .thumbnail_quality
        .as_deref()
        .map(|value| {
            value
                .parse::<u8>()
                .map_err(|_| "DOUJIN_THUMB_QUALITY 必須是 1 到 100 的整數")
        })
        .transpose()?;
    let reader_path = environment
        .reader_path
        .clone()
        .or(stored_reader)
        .or(file_reader);
    if reader_path
        .as_deref()
        .is_some_and(|path| !path.is_absolute())
    {
        return Err("reader path 必須是絕對路徑".into());
    }
    let cache_dir = environment
        .thumbnail_dir
        .clone()
        .or(file_cache_dir)
        .unwrap_or(default_cache_dir);
    let (width, height) = environment_size
        .or(stored_size)
        .or(file_size)
        .unwrap_or((300, 400));
    let quality = environment_quality
        .or(stored_quality)
        .or(file.thumb_quality)
        .unwrap_or(80);
    let thumbnail_config = ThumbnailConfig::new(cache_dir, width, height, quality)?;
    Ok(ResolvedStartupSettings {
        reader_path,
        thumbnail_config,
        overrides: ApplicationSettingsOverrides {
            reader_path: environment.reader_path,
            thumbnail_size: environment_size,
            thumbnail_quality: environment_quality,
        },
    })
}

fn resolve_config_path(config_directory: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        config_directory.join(path)
    }
}

fn optional_environment_text(name: &str) -> Result<Option<String>, std::env::VarError> {
    match std::env::var(name) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error),
    }
}

fn parse_thumbnail_size(value: &str) -> Result<(u32, u32), &'static str> {
    let (width, height) = value
        .split_once('x')
        .ok_or("thumbnail size 必須使用 WIDTHxHEIGHT 格式")?;
    let width = width
        .parse::<u32>()
        .map_err(|_| "thumbnail size 寬度無效")?;
    let height = height
        .parse::<u32>()
        .map_err(|_| "thumbnail size 高度無效")?;
    Ok((width, height))
}

fn run_external_search_worker<R, P>(
    application: SharedApplication<R>,
    provider: P,
    stopping: Arc<AtomicBool>,
) where
    R: RecycleBin + Send + 'static,
    P: ExternalMetadataProvider,
{
    while !stopping.load(Ordering::Acquire) {
        let due_job = match application.lock() {
            Ok(application) => match application.due_external_search_jobs(1) {
                Ok(jobs) => jobs.into_iter().next(),
                Err(error) => {
                    eprintln!("external search worker 無法讀取工作：{error}");
                    None
                }
            },
            Err(_) => {
                eprintln!("external search worker 無法取得 application service");
                return;
            }
        };
        let Some(due_job) = due_job else {
            thread::sleep(WORKER_POLL_INTERVAL);
            continue;
        };

        let request = match application.lock() {
            Ok(mut application) => match application.start_external_search_job(due_job.id) {
                Ok(ExternalSearchStartOutcome::Ready(request)) => request,
                Ok(ExternalSearchStartOutcome::Finished(_)) => continue,
                Err(error) => {
                    eprintln!("external search job {} 無法開始：{error}", due_job.id);
                    continue;
                }
            },
            Err(_) => {
                eprintln!("external search worker 無法取得 application service");
                return;
            }
        };

        let response = provider.search(&request);
        let finish_error = match application.lock() {
            Ok(mut application) => application
                .finish_external_search_job(due_job.id, response)
                .err()
                .map(|error| error.to_string()),
            Err(_) => {
                eprintln!("external search worker 無法取得 application service");
                return;
            }
        };
        if let Some(message) = finish_error {
            eprintln!("external search job {} 無法寫回：{message}", due_job.id);
            match application.lock() {
                Ok(mut application) => {
                    if let Err(error) =
                        application.requeue_interrupted_external_search_job(due_job.id, &message)
                    {
                        eprintln!("external search job {} 無法回復：{error}", due_job.id);
                    }
                }
                Err(_) => {
                    eprintln!("external search worker 無法取得 application service");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use doujin_storage::thumbnails::ThumbnailStatus;

    use super::*;

    #[derive(Debug, Clone, Copy)]
    struct NoopRecycleBin;

    impl RecycleBin for NoopRecycleBin {
        fn recycle(&self, _path: &Path) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn provider_chain_failure_keeps_both_sources_and_retryable_kind() {
        let combined = combine_provider_errors(
            ExternalSearchProviderError {
                kind: doujin_storage::jobs::ExternalSearchErrorKind::NoMatch,
                message: "找不到 E-Hentai gallery".to_owned(),
            },
            ExternalSearchProviderError {
                kind: doujin_storage::jobs::ExternalSearchErrorKind::Network,
                message: "DLsite 暫時無法連線".to_owned(),
            },
        );

        assert_eq!(
            doujin_storage::jobs::ExternalSearchErrorKind::Network,
            combined.kind
        );
        assert!(combined.message.contains("找不到 E-Hentai gallery"));
        assert!(combined.message.contains("DLsite 暫時無法連線"));
    }

    #[test]
    fn production_thumbnail_claim_does_not_enqueue_or_run_background_prewarm() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "doujin-http-explicit-thumbnail-{}-{unique}",
            std::process::id()
        ));
        let library = base.join("library");
        fs::create_dir_all(&library).expect("create library");
        fs::write(library.join("[circle] untracked.zip"), b"zip placeholder")
            .expect("create source");
        let repository = CatalogRepository::open_in_memory().expect("open catalog");
        let thumbnail_config =
            ThumbnailConfig::new(base.join("cache"), 300, 400, 80).expect("thumbnail config");
        let mut application =
            ApplicationService::with_thumbnails(repository, NoopRecycleBin, thumbnail_config);
        application
            .run_scan(&[doujin_scanner::ScanRoot {
                path: library,
                source: doujin_scanner::SourceKind::Downloads,
                label: "下載區".to_owned(),
            }])
            .expect("scan source");

        assert!(
            claim_next_queued_thumbnail(&mut application)
                .expect("claim queued thumbnail")
                .is_none(),
            "production claim must not turn an untracked collection into background work"
        );
        assert!(
            application
                .repository()
                .next_untracked_thumbnail_collection_id()
                .expect("untracked thumbnail lookup")
                .is_some()
        );

        application
            .prewarm_next_thumbnail()
            .expect("enqueue background prewarm")
            .expect("background thumbnail");
        assert!(
            claim_next_queued_thumbnail(&mut application)
                .expect("ignore background thumbnail")
                .is_none(),
            "production worker must not claim persisted background prewarm"
        );

        drop(application);
        fs::remove_dir_all(base).expect("remove test tree");
    }

    /// 掃描 `filenames` 建立收藏並全部完成為 Ready，不建立任何 cache 檔。
    /// 回傳（測試根目錄、application、依 ID 排序的（ID、來源檔、cache 路徑））。
    fn ready_thumbnails(
        name: &str,
        filenames: &[&str],
    ) -> (
        PathBuf,
        ApplicationService<NoopRecycleBin>,
        Vec<(i64, PathBuf, PathBuf)>,
    ) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "doujin-http-{name}-{}-{unique}",
            std::process::id()
        ));
        let library = base.join("library");
        fs::create_dir_all(&library).expect("create library");
        let sources = filenames
            .iter()
            .map(|filename| {
                let source = library.join(filename);
                fs::write(&source, b"zip placeholder").expect("create source");
                source
            })
            .collect::<Vec<_>>();
        let repository = CatalogRepository::open_in_memory().expect("open catalog");
        let thumbnail_config =
            ThumbnailConfig::new(base.join("cache"), 300, 400, 80).expect("thumbnail config");
        let mut application =
            ApplicationService::with_thumbnails(repository, NoopRecycleBin, thumbnail_config);
        application
            .run_scan(&[doujin_scanner::ScanRoot {
                path: library,
                source: doujin_scanner::SourceKind::Downloads,
                label: "下載區".to_owned(),
            }])
            .expect("scan source");
        let mut items = Vec::new();
        for source in sources {
            let collection_id = application
                .repository()
                .collection_id_for_current_path(&source)
                .expect("collection lookup")
                .expect("collection ID");
            application
                .request_thumbnail(collection_id)
                .expect("request thumbnail");
            application
                .start_thumbnail_generation(collection_id)
                .expect("start thumbnail");
            let state = application
                .finish_thumbnail_generation(
                    collection_id,
                    Ok(doujin_thumbnails::ThumbnailGenerationSuccess {
                        width: 300,
                        height: 400,
                    }),
                )
                .expect("finish thumbnail");
            assert_eq!(ThumbnailStatus::Ready, state.status);
            items.push((collection_id, source, state.cache_path));
        }
        items.sort_by_key(|(collection_id, _, _)| *collection_id);
        (base, application, items)
    }

    fn write_cache(cache_path: &Path) {
        fs::create_dir_all(cache_path.parent().expect("cache directory"))
            .expect("create cache directory");
        fs::write(cache_path, b"cached thumbnail").expect("write cache");
    }

    /// 建立兩筆 Ready thumbnail：一筆 cache 檔存在、一筆 cache 檔不存在。
    /// 回傳（測試根目錄、共用 application、cache 存在的 ID、cache 不存在的 ID）。
    fn ready_thumbnails_with_one_missing_cache(
        name: &str,
    ) -> (PathBuf, SharedApplication<NoopRecycleBin>, i64, i64) {
        let kept_name = "[circle] kept cache.zip";
        let (base, application, items) =
            ready_thumbnails(name, &[kept_name, "[circle] missing cache.zip"]);
        let mut kept_id = None;
        let mut missing_id = None;
        for (collection_id, source, cache_path) in items {
            if source.file_name().and_then(|name| name.to_str()) == Some(kept_name) {
                write_cache(&cache_path);
                kept_id = Some(collection_id);
            } else {
                missing_id = Some(collection_id);
            }
        }
        (
            base,
            share_application(application),
            kept_id.expect("kept ID"),
            missing_id.expect("missing ID"),
        )
    }

    fn thumbnail_status(
        application: &SharedApplication<NoopRecycleBin>,
        collection_id: i64,
    ) -> ThumbnailStatus {
        application
            .lock()
            .expect("application lock")
            .repository()
            .thumbnail_state(collection_id)
            .expect("thumbnail state")
            .status
    }

    #[test]
    fn background_thumbnail_reconcile_requeues_ready_without_cache_and_keeps_intact_ready() {
        let (base, application, kept_id, missing_id) =
            ready_thumbnails_with_one_missing_cache("reconcile-missing-cache");

        let enqueued = reconcile_existing_thumbnails(&application, &AtomicBool::new(false))
            .expect("reconcile thumbnails");

        assert_eq!(1, enqueued);
        assert_eq!(
            ThumbnailStatus::Pending,
            thumbnail_status(&application, missing_id)
        );
        assert_eq!(
            ThumbnailStatus::Ready,
            thumbnail_status(&application, kept_id)
        );

        drop(application);
        fs::remove_dir_all(base).expect("remove test tree");
    }

    #[test]
    fn background_thumbnail_reconcile_stops_before_first_item_when_stopping() {
        let (base, application, kept_id, missing_id) =
            ready_thumbnails_with_one_missing_cache("reconcile-stopping");

        let enqueued = reconcile_existing_thumbnails(&application, &AtomicBool::new(true))
            .expect("reconcile thumbnails");

        assert_eq!(0, enqueued);
        assert_eq!(
            ThumbnailStatus::Ready,
            thumbnail_status(&application, missing_id)
        );
        assert_eq!(
            ThumbnailStatus::Ready,
            thumbnail_status(&application, kept_id)
        );

        drop(application);
        fs::remove_dir_all(base).expect("remove test tree");
    }

    #[test]
    fn background_thumbnail_write_back_uses_input_changed_after_observation() {
        let (base, application, kept_id, _missing_id) =
            ready_thumbnails_with_one_missing_cache("reconcile-input-changed");
        let observation = application
            .lock()
            .expect("application lock")
            .thumbnail_request_input(kept_id)
            .expect("input before change")
            .observe()
            .expect("observe before change");

        application
            .lock()
            .expect("application lock")
            .save_application_settings(None, 480, 640, 100, None, 48, None)
            .expect("save thumbnail settings");
        let changed_input = application
            .lock()
            .expect("application lock")
            .thumbnail_request_input(kept_id)
            .expect("input after change");
        assert_eq!("480x640-q100-webp-v1", changed_input.settings_fingerprint);

        write_back_thumbnail(&application, observation)
            .expect("application lock")
            .expect("write back observation");

        let state = application
            .lock()
            .expect("application lock")
            .repository()
            .thumbnail_state(kept_id)
            .expect("thumbnail state");
        assert_eq!(
            changed_input.settings_fingerprint,
            state.settings_fingerprint
        );
        assert_eq!(changed_input.cache_path, state.cache_path);

        drop(application);
        fs::remove_dir_all(base).expect("remove test tree");
    }

    #[test]
    fn background_thumbnail_reconcile_skips_failed_item_and_continues() {
        let (base, application, items) = ready_thumbnails(
            "reconcile-skip-error",
            &[
                "[circle] first.zip",
                "[circle] second.zip",
                "[circle] third.zip",
            ],
        );
        let (removed_id, removed_source, _) = &items[0];
        let (kept_id, _, kept_cache) = &items[1];
        let (missing_id, _, _) = &items[2];
        fs::remove_file(removed_source).expect("remove first source");
        write_cache(kept_cache);
        let application = share_application(application);

        let enqueued = reconcile_existing_thumbnails(&application, &AtomicBool::new(false))
            .expect("reconcile thumbnails");

        assert_eq!(1, enqueued);
        assert_eq!(
            ThumbnailStatus::Pending,
            thumbnail_status(&application, *missing_id)
        );
        assert_eq!(
            ThumbnailStatus::Ready,
            thumbnail_status(&application, *kept_id)
        );
        assert_eq!(
            ThumbnailStatus::Ready,
            thumbnail_status(&application, *removed_id)
        );

        drop(application);
        fs::remove_dir_all(base).expect("remove test tree");
    }

    #[test]
    fn startup_settings_follow_environment_then_database_then_file_then_defaults() {
        let base = std::env::temp_dir().join("doujin-http-settings-precedence");
        let database = base.join("catalog.db");
        let config_directory = base.join("config");
        let file = || FileSettings {
            viewer_path: Some(PathBuf::from("file-reader.exe")),
            thumb_dir: Some(PathBuf::from("file-cache")),
            thumb_size: Some("200x300".to_owned()),
            thumb_quality: Some(60),
        };
        let stored = || StoredApplicationSettings {
            reader_path: Some(base.join("stored-reader.exe")),
            thumbnail_width: 300,
            thumbnail_height: 400,
            thumbnail_quality: 70,
            default_archive_root_id: None,
            commercial_archive_root_id: None,
            library_batch_size: doujin_storage::settings::DEFAULT_LIBRARY_BATCH_SIZE,
            updated_at: "2026-08-12T00:00:00.000Z".to_owned(),
        };
        let environment = EnvironmentSettings {
            reader_path: Some(base.join("environment-reader.exe")),
            thumbnail_dir: Some(base.join("environment-cache")),
            thumbnail_size: Some("500x600".to_owned()),
            thumbnail_quality: Some("90".to_owned()),
        };

        let environment_result = resolve_startup_settings(
            &database,
            &config_directory,
            file(),
            Some(stored()),
            environment,
        )
        .expect("environment settings");
        assert_eq!(
            Some(base.join("environment-reader.exe")),
            environment_result.reader_path
        );
        assert_eq!(
            base.join("environment-cache"),
            environment_result.thumbnail_config.cache_dir
        );
        assert_eq!(500, environment_result.thumbnail_config.width);
        assert_eq!(600, environment_result.thumbnail_config.height);
        assert_eq!(90, environment_result.thumbnail_config.quality);
        assert!(environment_result.overrides.reader_path.is_some());

        let stored_result = resolve_startup_settings(
            &database,
            &config_directory,
            file(),
            Some(stored()),
            EnvironmentSettings::default(),
        )
        .expect("stored settings");
        assert_eq!(
            Some(base.join("stored-reader.exe")),
            stored_result.reader_path
        );
        assert_eq!(300, stored_result.thumbnail_config.width);
        assert_eq!(400, stored_result.thumbnail_config.height);
        assert_eq!(70, stored_result.thumbnail_config.quality);
        assert_eq!(
            config_directory.join("file-cache"),
            stored_result.thumbnail_config.cache_dir
        );

        let file_result = resolve_startup_settings(
            &database,
            &config_directory,
            file(),
            None,
            EnvironmentSettings::default(),
        )
        .expect("file settings");
        assert_eq!(
            Some(config_directory.join("file-reader.exe")),
            file_result.reader_path
        );
        assert_eq!(200, file_result.thumbnail_config.width);
        assert_eq!(300, file_result.thumbnail_config.height);
        assert_eq!(60, file_result.thumbnail_config.quality);

        let default_result = resolve_startup_settings(
            &database,
            &config_directory,
            FileSettings::default(),
            None,
            EnvironmentSettings::default(),
        )
        .expect("default settings");
        assert_eq!(None, default_result.reader_path);
        assert_eq!(300, default_result.thumbnail_config.width);
        assert_eq!(400, default_result.thumbnail_config.height);
        assert_eq!(80, default_result.thumbnail_config.quality);
        assert_eq!(
            base.join("catalog.db.thumbnails"),
            default_result.thumbnail_config.cache_dir
        );
    }

    #[test]
    fn startup_rejects_invalid_thumbnail_file_settings() {
        let base = std::env::temp_dir().join("doujin-http-invalid-settings");
        let result = resolve_startup_settings(
            &base.join("catalog.db"),
            &base,
            FileSettings {
                thumb_size: Some("300*400".to_owned()),
                ..FileSettings::default()
            },
            None,
            EnvironmentSettings::default(),
        );
        assert!(result.is_err());
    }
}
