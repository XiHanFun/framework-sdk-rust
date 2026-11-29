//! 宿主回调（`invocation.md` §5）：插件以会话令牌回调宿主的 `Host.Invoke` 与 `Host.Publish`，宿主以插件身份执行。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::SystemTime;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tonic::Code;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;

use super::convert::{metadata_of, proto_envelope, result_of};
use super::endpoint::{Connector, Endpoint};
use super::messages::{PHASE_PUBLISH, REASON_NO_ENDPOINT, REASON_REQUEST_NOT_JSON, denied, failed, host_unavailable, session_invalid, tenant_denied};
use super::types::Envelope;
use super::v1::host_client::HostClient;
use super::{PERMISSION_MESSAGING, PERMISSION_PIPELINE, SESSION_METADATA_KEY, v1};
use crate::invocation::{self, CancellationToken, Context};
use crate::operation;
use crate::primitives::{Error, Result, json};

/// 宿主回调服务的客户端：每次调用带会话令牌，追踪、截止时间与已登记的 Baggage 取自调用上下文（`invocation.md` §5）。
///
/// 在调用与投递里经 [`host`] 取得，在调用之外经 [`Configuration::host`](super::Configuration::host)。发出之前依次核对，不合即不发请求：
///
/// 1. 回调端点：`XIHAN_PLUGIN_HOST_ADDRESS` 里没有本运行时能连的项时（[`Host::endpoint`] 为 `None`），`PLUGINS_UNAVAILABLE_001` +
///    `plugins.host.unavailable`（`reason` 为 `no supported callback endpoint`）；
/// 2. 权限：所需的权限（`Host.Invoke` 要 `capability:kernel.pipeline`，`Host.Publish` 要 `capability:messaging.queue`）在清单
///    `permissions` 里、也在 `Configure` 下发的 `granted_permissions` 里，否则 `PLUGINS_DENIED_002` + `plugins.callback.denied`；
/// 3. 租户：上下文的 `xihan.tenant` 必须是宿主此刻交给本插件处理的某个调用或投递的租户（同一租户可以同时有多个），否则
///    `PLUGINS_DENIED_002` + `plugins.callback.tenant_denied`；宿主没有在处理本插件的调用时（调用已结束、后台回调）不能带租户；
/// 4. 上下文的截止时间已到（截止令牌已触发，或按时钟已过）按 `DeadlineExceeded`（`KERNEL_TIMEOUT_001`），已被取消按「`Cancelled`，取消信号已触发」
///    （`KERNEL_CANCELLED_001`），与下面映射表的那一行相同；发出之后上下文取消时放弃这次调用，按同样的两行给出结果。
///
/// 第 2、3 项与宿主的顺序相同、给出同样的错误；`Host.Publish` 的每一项都是整批的结果。信封的 `xihantenant` 扩展不在本地核对，由宿主
/// 逐项判定。
///
/// 回调客户端已关闭（`invocation.md` §5，ADR-0328）：运行时收尾时（[`Running::wait`](super::Running::wait) 停止服务之后，`Stop`、
/// stdin 关闭、SIGTERM 与 [`Running::shutdown`](super::Running::shutdown) 都经这一步）关闭它、释放与宿主的连接。插件代码留下的
/// `Arc<Host>` 之后的回调不发请求、也不重新连接，结果与映射表「`Cancelled`，取消信号没有触发；`Unavailable`；连接失败」那一行相同：
/// `PLUGINS_UNAVAILABLE_001` + `plugins.host.unavailable`，`reason` 为 `Unavailable: the host client is closed`，`Host.Publish` 每一项
/// 都是它。它不是发出之前的核对，而是发出这一步本身：上面四项与 [`Host::invoke_json`] 的请求编码都在它之前，不合时照旧是它们的错误。
/// 关闭切断进行中的回调，结果同样是那一行；上下文的截止时间已到或已被取消时按第 4 项的两行。
///
/// 宿主的 gRPC 状态按 `invocation.md` §5 的表映射（向量 `plugin/callback-status.json`），只按表、不另按时钟或令牌改写（超时的归因交给
/// 插件自己管道里的截止时间步骤，RFC-0003 规则 1）：`Unauthenticated` 为 `plugins.callback.session_invalid`，`PermissionDenied` 为
/// `plugins.callback.denied`，`DeadlineExceeded` 为 `KERNEL_TIMEOUT_001`，上下文已取消时的 `Cancelled` 为 `KERNEL_CANCELLED_001`，
/// 其余的 `Cancelled`、`Unavailable` 与连接失败为 `plugins.host.unavailable`，`Host.Invoke` 的 `Unimplemented` 与 `InvalidArgument`
/// 为 `kernel.operation.unknown` 与 `kernel.operation.invalid_payload`，其余为 `plugins.process.failed`。tonic 按截止时间在本端中止
/// 调用时报的 `Cancelled`（`Timeout expired`）先换成 `DeadlineExceeded`。
pub struct Host {
    endpoint: Option<Endpoint>,
    plugin: String,
    session: MetadataValue<tonic::metadata::Ascii>,
    /// 回调的 gRPC 客户端：没有可用的回调端点时为 `None`；关闭时取走，释放与宿主的连接。
    client: Mutex<Option<HostClient<Channel>>>,
    /// 回调客户端已关闭（ADR-0328）：之后的回调不发请求、不重新连接，进行中的回调被切断。
    closed: CancellationToken,
    grants: Arc<Grants>,
    tenants: Arc<Tenants>,
}

/// 回调客户端已关闭时 `reason` 里状态名之后的说明（`Unavailable: the host client is closed`）：规范不规定说明，与 Go、TypeScript、
/// Java、Python、PHP 写同一句（ADR-0349）。
const CLOSED_CLIENT_MESSAGE: &str = "the host client is closed";

/// 对象袋里放宿主客户端的类型。
#[derive(Clone)]
pub(crate) struct HostHandle(pub(crate) Arc<Host>);

/// 取当前调用的宿主客户端：运行时在每次 `Invoke` 与 `HandleEvent` 的上下文里放入它；上下文不是运行时交给处理器的（不在插件的调用里）
/// 时为 `None`。宿主没有给出能连的回调端点时同样有客户端，回调以 `plugins.host.unavailable` 失败；运行时收尾之后它已关闭，回调同样以
/// `plugins.host.unavailable` 失败、不发请求（见 [`Host`]）。
pub fn host(ctx: &Context) -> Option<Arc<Host>> {
    ctx.item::<HostHandle>().map(|handle| Arc::clone(&handle.0))
}

/// 回调的两种 RPC（`invocation.md` §5）；`Invoke` 带操作 ID。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Rpc<'a> {
    /// `Host.Invoke`。
    Invoke(&'a str),
    /// `Host.Publish`。
    Publish,
}

impl Rpc<'_> {
    /// 所需的权限。
    fn permission(self) -> &'static str {
        match self {
            Self::Invoke(_) => PERMISSION_PIPELINE,
            Self::Publish => PERMISSION_MESSAGING,
        }
    }

    /// 错误的 `phase`：操作 ID 或 `publish`。
    fn phase(&self) -> &str {
        match self {
            Self::Invoke(operation) => operation,
            Self::Publish => PHASE_PUBLISH,
        }
    }
}

impl Host {
    /// 用选好的回调端点创建；连接是惰性的，第一次回调时才建立。没有端点时不建连接，回调在本地失败。要在 tokio 运行时里调用。
    pub(crate) fn new(
        endpoint: Option<Endpoint>,
        plugin: &str,
        session: &str,
        grants: Arc<Grants>,
        tenants: Arc<Tenants>,
    ) -> std::result::Result<Self, String> {
        let session = MetadataValue::try_from(session).map_err(|_| format!("The session token cannot be sent as the '{SESSION_METADATA_KEY}' metadata."))?;
        // URI 只是占位：真正的地址来自端点，连接器按它拨号
        let client = endpoint.clone().map(|endpoint| {
            HostClient::new(tonic::transport::Endpoint::from_static("http://xihan.plugin.host").connect_with_connector_lazy(Connector { endpoint }))
        });
        Ok(Self { endpoint, plugin: plugin.to_owned(), session, client: Mutex::new(client), closed: CancellationToken::new(), grants, tenants })
    }

    /// 关闭回调客户端（`invocation.md` §5「回调客户端已关闭」，ADR-0328）：运行时收尾时调用。之后的回调在本地核对之后不发请求、不重新
    /// 连接，进行中的回调被切断，结果都是 `plugins.host.unavailable`（`reason` 为 `Unavailable: the host client is closed`）；重复调用
    /// 什么都不做。
    pub(crate) fn close(&self) {
        // 先置上已关闭再释放连接：进行中的回调醒来时一定看得到已关闭，按它报结果，不落到 gRPC 库自己的状态与文字
        self.closed.cancel();
        // 只释放这里留着的一份；进行中的回调各自持有的那份在它们被切断、返回时丢弃，最后一份丢弃时连接关闭
        drop(self.client.lock().unwrap_or_else(PoisonError::into_inner).take());
    }

    /// 回调用的宿主端点：`XIHAN_PLUGIN_HOST_ADDRESS` 里第一个本运行时能连的项；没有时为 `None`，回调以 `plugins.host.unavailable` 失败。
    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.endpoint.as_ref()
    }

    /// 以插件身份经宿主的完整管道调用一个操作（`Host.Invoke`），成功时返回响应载荷；`payload` 是请求类型的 JSON，空等价于 `{}`。
    ///
    /// 宿主的业务失败原样返回（`Status.error` 按 `invocation.md` §3 读入）；本地核对、已关闭与 gRPC 状态的映射见 [`Host`]。调用随上下文的
    /// 截止时间设置 gRPC 截止时间，上下文取消或回调客户端关闭时放弃这次调用。
    pub async fn invoke(&self, ctx: &Context, operation: &str, payload: impl Into<Vec<u8>>) -> Result<Vec<u8>> {
        let rpc = Rpc::Invoke(operation);
        self.check(ctx, rpc)?;
        let mut client = self.sender(rpc)?;
        let request = self.request(ctx, v1::InvokeRequest { operation: operation.to_owned(), payload: payload.into(), metadata: Some(metadata_of(ctx)) });
        let response = tokio::select! {
            biased;
            // 上下文取消就放弃这次调用：丢弃请求的 future 会让 gRPC 取消它，宿主那边随之取消。排在已关闭之前：截止时间已到或调用方
            // 取消时按映射表相应的行，不按已关闭
            () = ctx.done() => return Err(self.abandoned(ctx, rpc)),
            // 回调途中客户端关闭同样放弃这次调用；排在应答之前，关闭之后不会再把请求交给 gRPC
            () = self.closed.cancelled() => return Err(self.closed_failure(rpc)),
            response = client.invoke(request) => response,
        };
        match response {
            Ok(response) => {
                let response = response.into_inner();
                result_of(response.status.as_ref(), &self.plugin, operation).map(|()| response.payload)
            }
            Err(status) => Err(self.status_error(ctx, rpc, &status)),
        }
    }

    /// 同 [`Host::invoke`]，请求与响应是类型化的对象，与 [`Invoker`](crate::operation::Invoker) 的入口对称：请求按
    /// [`json::to_vec`] 写成载荷（类型化的写法：非有限的浮点写不出，写出的文本嵌套超过 64 层、有重复成员或 `RawValue` 里有孤立代理项
    /// 的转义也写不出，ADR-0340），响应载荷按 [`json::from_slice`] 读成 `Res`（先过共同的 JSON 读取检查，数字按值模型）。
    ///
    /// 发出之前的核对（回调端点、权限、租户、截止时间与取消，见 [`Host`]）先于编码，编码先于回调客户端已关闭（发出这一步，ADR-0328）。
    /// 请求写不出时不发请求，响应读不成 `Res` 时丢掉响应，两者都是插件一侧的失败 `PLUGINS_UNEXPECTED_001` + `plugins.process.failed`：
    /// `phase` 为操作 ID，`reason` 分别是 `the request cannot be written as JSON` 与 `the response does not match the expected type at
    /// '<路径>'`（只写出错位置的 JSON 路径，不带值）。宿主的业务失败、已关闭与 gRPC 状态的映射同 `invoke`。
    pub async fn invoke_json<Req, Res>(&self, ctx: &Context, operation: &str, request: &Req) -> Result<Res>
    where
        Req: Serialize + ?Sized,
        Res: DeserializeOwned,
    {
        // 先过发出之前的核对：不能发出的回调报的是不能发出的原因，不论它的请求写不写得出。已关闭在 invoke 里、编码之后才看：写不出
        // 是请求本身的错误，任何时候重试都不会成功，不让暂时的不可用遮住它（ADR-0328）
        self.check(ctx, Rpc::Invoke(operation))?;
        let payload = json::to_vec(request).map_err(|_| failed(&self.plugin, operation, REASON_REQUEST_NOT_JSON))?;
        let response = self.invoke(ctx, operation, payload).await?;
        json::from_slice(&response)
            .map_err(|error| failed(&self.plugin, operation, format!("the response does not match the expected type at '{}'", error.path())))
    }

    /// 经宿主的消息代理发布消息（`Host.Publish`），结果与 `envelopes` 一一对应；空列表不发请求。
    ///
    /// 本地核对、已关闭与 RPC 失败都是整批的结果：每一项都是同一个错误（见 [`Host`]）。宿主返回的结果数与信封数不同时，每一项都是
    /// `PLUGINS_UNEXPECTED_001` + `plugins.process.failed`（`phase` 为 `publish`）。宿主在这次 RPC 的上下文里发布，信封缺的租户、主体
    /// 等扩展属性由宿主从上下文补齐。信封的 `data` 是字节、原样发出，没有逐项编码这一步。
    pub async fn publish(&self, ctx: &Context, envelopes: Vec<Envelope>) -> Vec<Result<()>> {
        let count = envelopes.len();
        if count == 0 {
            return Vec::new();
        }
        let mut client = match self.check(ctx, Rpc::Publish).and_then(|()| self.sender(Rpc::Publish)) {
            Ok(client) => client,
            Err(error) => return vec![Err(error); count],
        };
        let request =
            self.request(ctx, v1::PublishRequest { envelopes: envelopes.into_iter().map(proto_envelope).collect(), metadata: Some(metadata_of(ctx)) });
        let response = tokio::select! {
            biased;
            // 先后同 invoke：上下文结束、客户端关闭、应答
            () = ctx.done() => return vec![Err(self.abandoned(ctx, Rpc::Publish)); count],
            () = self.closed.cancelled() => return vec![Err(self.closed_failure(Rpc::Publish)); count],
            response = client.publish(request) => response,
        };
        match response {
            Ok(response) => {
                let results = response.into_inner().results;
                if results.len() != count {
                    let error = failed(&self.plugin, PHASE_PUBLISH, format!("the host returned {} results for {count} envelopes", results.len()));
                    return vec![Err(error); count];
                }
                results.iter().map(|status| result_of(Some(status), &self.plugin, PHASE_PUBLISH)).collect()
            }
            Err(status) => vec![Err(self.status_error(ctx, Rpc::Publish, &status)); count],
        }
    }

    /// 发出之前的核对（`invocation.md` §5），依次：回调端点，权限，租户，上下文的截止时间与取消。规范在截止时间之后还有元数据的一项
    /// （ADR-0347），Rust 的 Baggage 值总是合法的 UTF-8，没有这一步（见 `metadata_of`）。回调客户端已关闭不在这里，见 [`Host::sender`]。
    fn check(&self, ctx: &Context, rpc: Rpc<'_>) -> Result<()> {
        // 看端点而不是客户端：关闭之后客户端已被取走，没有端点仍报没有端点，已关闭排在最后
        if self.endpoint.is_none() {
            return Err(host_unavailable(&self.plugin, REASON_NO_ENDPOINT));
        }
        let permission = rpc.permission();
        if !self.grants.allows(permission) {
            return Err(denied(&self.plugin, permission));
        }
        if let Some(tenant) = ctx.tenant().filter(|tenant| !self.tenants.contains(tenant)) {
            return Err(tenant_denied(&self.plugin, tenant));
        }
        // 注定超时或已被放弃的调用不发出；结果与映射表相应的一行相同。截止令牌触发时上下文令牌也已触发，由 abandoned 归因
        if ctx.is_expired(SystemTime::now()) || ctx.is_cancelled() {
            return Err(self.abandoned(ctx, rpc));
        }
        Ok(())
    }

    /// 发出这一步（`invocation.md` §5「回调客户端已关闭」，ADR-0328）：取回调的客户端；已关闭时不发请求、不重新连接，结果是
    /// [`Host::closed_failure`]。排在 [`Host::check`] 与请求的编码之后，调用方先过它们。
    fn sender(&self, rpc: Rpc<'_>) -> Result<HostClient<Channel>> {
        // check 已经排除了没有端点：这里的 None 只能是关闭时取走了。关闭先置上已关闭再取走，取到的这份若恰好在两步之间，发出时的
        // select 先看到已关闭、不会把请求交给 gRPC
        self.client.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or_else(|| self.closed_failure(rpc))
    }

    /// 回调客户端已关闭的结果：与映射表「`Cancelled`，取消信号没有触发；`Unavailable`；连接失败」同一行，`PLUGINS_UNAVAILABLE_001` +
    /// `plugins.host.unavailable`，`reason` 为 `Unavailable: the host client is closed`（ADR-0328、ADR-0349）。
    fn closed_failure(&self, rpc: Rpc<'_>) -> Error {
        callback_failure(rpc, Code::Unavailable, CLOSED_CLIENT_MESSAGE, false, &self.plugin)
    }

    /// 包装请求：带会话令牌，按上下文的剩余时间设置 gRPC 截止时间（与 `metadata.deadline` 相同）。
    fn request<T>(&self, ctx: &Context, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request.metadata_mut().insert(SESSION_METADATA_KEY, self.session.clone());
        if let Some(remaining) = ctx.remaining_time(SystemTime::now()) {
            request.set_timeout(remaining);
        }
        request
    }

    /// 上下文的截止时间已过或已被取消、回调不发出或被放弃时的结果（`invocation.md` §5）：截止令牌已触发或按时钟已过截止时间按
    /// `DeadlineExceeded`，否则按「`Cancelled`，取消信号已触发」。上下文的截止时间就是 gRPC 截止时间，到点时 gRPC 自己也以截止时间
    /// 中止，两者给出同一行。
    fn abandoned(&self, ctx: &Context, rpc: Rpc<'_>) -> Error {
        // 先看截止令牌：它由定时器按单调时钟触发，墙上时钟可能还差一点才到截止时间，只按时钟判断会把截止时间当成调用方取消
        let code = if ctx.deadline_fired() || ctx.is_expired(SystemTime::now()) { Code::DeadlineExceeded } else { Code::Cancelled };
        callback_failure(rpc, code, "", true, &self.plugin)
    }

    /// gRPC 失败 → 错误：库自己的叫法先换成标准状态，再只按 [`callback_failure`] 的表映射。
    fn status_error(&self, ctx: &Context, rpc: Rpc<'_>, status: &tonic::Status) -> Error {
        callback_failure(rpc, standard_code(status), status.message(), ctx.is_cancelled(), &self.plugin)
    }
}

/// gRPC 库自己的叫法换成标准状态（`invocation.md` §5）：tonic 按截止时间在本端中止调用时以 `Cancelled` 报 `Timeout expired`
/// （[`tonic::TimeoutExpired`]），按 `DeadlineExceeded`；其余原样。
fn standard_code(status: &tonic::Status) -> Code {
    if status.code() == Code::Cancelled && status.message() == tonic::TimeoutExpired(()).to_string() { Code::DeadlineExceeded } else { status.code() }
}

impl fmt::Debug for Host {
    // 会话令牌不写进调试输出
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Host").field("endpoint", &self.endpoint).field("plugin", &self.plugin).finish_non_exhaustive()
    }
}

/// gRPC 状态码 0–16 的 PascalCase 名字（`invocation.md` §3），下标即状态码。
const STATUS_NAMES: [&str; 17] = [
    "OK",
    "Cancelled",
    "Unknown",
    "InvalidArgument",
    "DeadlineExceeded",
    "NotFound",
    "AlreadyExists",
    "PermissionDenied",
    "ResourceExhausted",
    "FailedPrecondition",
    "Aborted",
    "OutOfRange",
    "Unimplemented",
    "Internal",
    "Unavailable",
    "DataLoss",
    "Unauthenticated",
];

/// `reason` 里的 `<状态名>: <说明>`（`invocation.md` §3）：说明原样取状态的消息，可以为空。
fn status_reason(code: Code, message: &str) -> String {
    // tonic 把不认识的状态码读成 Unknown，下标总在表里
    let name = usize::try_from(i32::from(code)).ok().and_then(|index| STATUS_NAMES.get(index)).copied().unwrap_or("Unknown");
    format!("{name}: {message}")
}

/// 回调的 gRPC 失败映射成错误（`invocation.md` §5 的表，向量 `plugin/callback-status.json`）：`code` 与 `message` 是 gRPC 状态
/// （连接失败按 `Unavailable`），`context_cancelled` 是回调所在的调用上下文的取消信号是否已触发。
pub(crate) fn callback_failure(rpc: Rpc<'_>, code: Code, message: &str, context_cancelled: bool, plugin: &str) -> Error {
    match (code, rpc) {
        (Code::Unauthenticated, _) => session_invalid(),
        (Code::PermissionDenied, _) => denied(plugin, rpc.permission()),
        (Code::DeadlineExceeded, _) => invocation::deadline_exceeded(),
        // Cancelled 只在调用方确实取消时算取消；调用方没有取消的 Cancelled 是连接被宿主或网络切断，与 Unavailable 同样处理
        (Code::Cancelled, _) if context_cancelled => invocation::cancelled(),
        (Code::Cancelled | Code::Unavailable, _) => host_unavailable(plugin, status_reason(code, message)),
        // Unimplemented 与 InvalidArgument 只对 Host.Invoke 有操作层面的含义；Host.Publish 的这两种落到最后一项
        (Code::Unimplemented, Rpc::Invoke(id)) => operation::not_found(id),
        (Code::InvalidArgument, Rpc::Invoke(id)) => operation::invalid_payload(id, message),
        _ => failed(plugin, rpc.phase(), status_reason(code, message)),
    }
}

/// 插件的权限：清单声明的与宿主授予的，两边都有才放行。
pub(crate) struct Grants {
    declared: Vec<String>,
    granted: RwLock<Vec<String>>,
}

impl Grants {
    /// 以清单声明的权限创建；`Configure` 之前什么都没授予。
    pub(crate) fn new(declared: Vec<String>) -> Self {
        Self { declared, granted: RwLock::new(Vec::new()) }
    }

    /// 记下 `Configure` 下发的授予。
    pub(crate) fn grant(&self, granted: Vec<String>) {
        // 锁里只有整体赋值，中毒时照常使用
        *self.granted.write().unwrap_or_else(PoisonError::into_inner) = granted;
    }

    /// 声明并且已被授予；授予多于声明的部分不放行。
    pub(crate) fn allows(&self, permission: &str) -> bool {
        self.declared.iter().any(|declared| declared == permission)
            && self.granted.read().unwrap_or_else(PoisonError::into_inner).iter().any(|granted| granted == permission)
    }
}

/// 宿主此刻交给插件处理的调用与投递的租户：按租户计数，调用结束时减掉；条目数不超过在途调用数。
#[derive(Default)]
pub(crate) struct Tenants {
    active: Mutex<HashMap<String, usize>>,
}

impl Tenants {
    /// 登记一个在途调用的租户；不带租户的调用不登记。返回的凭据丢弃时撤销。
    pub(crate) fn enter(self: &Arc<Self>, tenant: Option<&str>) -> TenantGuard {
        if let Some(tenant) = tenant {
            *self.lock().entry(tenant.to_owned()).or_insert(0) += 1;
        }
        TenantGuard { tenants: Arc::clone(self), tenant: tenant.map(str::to_owned) }
    }

    /// 判断这个租户是不是某个在途调用的租户。
    pub(crate) fn contains(&self, tenant: &str) -> bool {
        self.lock().contains_key(tenant)
    }

    // 锁里只有计数的增减，中毒时照常使用
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 在途调用的租户凭据：宿主的这次 RPC 结束（含宿主取消）时丢弃。
pub(crate) struct TenantGuard {
    tenants: Arc<Tenants>,
    tenant: Option<String>,
}

impl Drop for TenantGuard {
    fn drop(&mut self) {
        if let Some(tenant) = self.tenant.take() {
            let mut active = self.tenants.lock();
            if let Some(count) = active.get_mut(&tenant) {
                *count -= 1;
                if *count == 0 {
                    active.remove(&tenant);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::Value;
    use tokio::sync::Notify;

    use super::super::endpoint::Network;
    use super::super::messages::{ERROR_CODE_UNAVAILABLE, MESSAGE_HOST_UNAVAILABLE};
    use super::super::v1::host_server::{Host as HostRpc, HostServer};
    use super::*;
    use crate::invocation::{ERROR_CODE_CANCELLED, ERROR_CODE_DEADLINE_EXCEEDED, MESSAGE_CANCELLED, MESSAGE_DEADLINE_EXCEEDED};

    /// 慢的回调服务：记下收到的请求数并通知，之后很久才应答，回调在应答之前就会被放弃。
    #[derive(Default)]
    struct SlowHost {
        received: AtomicUsize,
        arrived: Notify,
    }

    /// 回调服务的实现：包一层 `Arc` 让测试里还能读到计数。
    struct SlowHostService(Arc<SlowHost>);

    impl SlowHostService {
        /// 记下一次请求并通知等待方，再睡到测试结束。
        async fn arrive(&self) {
            self.0.received.fetch_add(1, Ordering::SeqCst);
            self.0.arrived.notify_one();
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }

    #[tonic::async_trait]
    impl HostRpc for SlowHostService {
        async fn invoke(&self, _: tonic::Request<v1::InvokeRequest>) -> std::result::Result<tonic::Response<v1::InvokeResponse>, tonic::Status> {
            self.arrive().await;
            Ok(tonic::Response::new(v1::InvokeResponse::default()))
        }

        async fn publish(&self, _: tonic::Request<v1::PublishRequest>) -> std::result::Result<tonic::Response<v1::PublishResponse>, tonic::Status> {
            self.arrive().await;
            Ok(tonic::Response::new(v1::PublishResponse::default()))
        }
    }

    /// 在回环 TCP 上起慢的回调服务，返回连它的宿主客户端（两种回调的权限都已声明并授予）。
    async fn slow_host(host: &Arc<SlowHost>) -> Host {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = HostServer::new(SlowHostService(Arc::clone(host)));
        tokio::spawn(tonic::transport::Server::builder().serve_with_incoming(service, tokio_stream::wrappers::TcpListenerStream::new(listener)));
        let permissions = vec![PERMISSION_PIPELINE.to_owned(), PERMISSION_MESSAGING.to_owned()];
        let grants = Arc::new(Grants::new(permissions.clone()));
        grants.grant(permissions);
        Host::new(Some(Endpoint::new(Network::Tcp, address.to_string())), "probe.plugin", "token", grants, Arc::default()).unwrap()
    }

    /// 错误的码与消息键。
    fn keyed(error: &Error) -> (String, Option<String>) {
        (error.code().to_owned(), error.message_key().map(str::to_owned))
    }

    /// 截止令牌由定时器按单调时钟触发，可能比墙上时钟先到截止时间（两钟漂移、校时）：发出前的核对与途中的放弃都按
    /// `DeadlineExceeded`，归因先看截止令牌、不只看时钟（`invocation.md` §5）。
    #[tokio::test]
    async fn a_fired_deadline_is_a_deadline_before_the_clock_reaches_it() {
        let slow = Arc::new(SlowHost::default());
        let host = slow_host(&slow).await;
        let timeout = (ERROR_CODE_DEADLINE_EXCEEDED.to_owned(), Some(MESSAGE_DEADLINE_EXCEEDED.to_owned()));
        let envelopes = || vec![Envelope::new("orders.created", "e1", "probe", "created")];

        // 发出前：截止令牌已触发而墙上时钟离截止时间还有一分钟，本地核对按截止时间已到拒绝、不发请求
        let fired = Context::builder().timeout(Duration::from_secs(60)).build();
        fired.fire_deadline_now();
        assert!(fired.is_cancelled() && !fired.is_expired(SystemTime::now()));
        assert_eq!(keyed(&host.invoke(&fired, "orders.get", Vec::new()).await.unwrap_err()), timeout);
        let published = host.publish(&fired, envelopes()).await;
        assert_eq!(published.iter().map(|result| keyed(result.as_ref().unwrap_err())).collect::<Vec<_>>(), vec![timeout.clone()]);
        assert_eq!(slow.received.load(Ordering::SeqCst), 0, "nothing is sent");

        // 途中：请求到了宿主之后截止令牌才触发，放弃这次回调同样按截止时间
        let ctx = Context::builder().timeout(Duration::from_secs(60)).build();
        let fire_on_arrival = async {
            slow.arrived.notified().await;
            ctx.fire_deadline_now();
        };
        let (invoked, ()) = tokio::join!(host.invoke(&ctx, "orders.get", Vec::new()), fire_on_arrival);
        assert_eq!(keyed(&invoked.unwrap_err()), timeout);
        let ctx = Context::builder().timeout(Duration::from_secs(60)).build();
        let fire_on_arrival = async {
            slow.arrived.notified().await;
            ctx.fire_deadline_now();
        };
        let (published, ()) = tokio::join!(host.publish(&ctx, envelopes()), fire_on_arrival);
        assert_eq!(published.iter().map(|result| keyed(result.as_ref().unwrap_err())).collect::<Vec<_>>(), vec![timeout]);
        assert_eq!(slow.received.load(Ordering::SeqCst), 2, "both callbacks were sent");
    }

    /// 回调途中关闭（`invocation.md` §5，ADR-0328）：切断进行中的回调，结果是已关闭；上下文的截止时间同时已到、或调用方同时取消时按
    /// 映射表相应的行。关闭之后的回调不发请求，重复关闭什么都不做；没有端点的客户端关闭之后仍先报没有端点。
    #[tokio::test]
    async fn closing_cuts_callbacks_unless_the_context_has_ended() {
        let unavailable = (ERROR_CODE_UNAVAILABLE.to_owned(), Some(MESSAGE_HOST_UNAVAILABLE.to_owned()));
        let reason = |error: &Error| serde_json::to_value(error.details()).unwrap()["reason"].clone();
        let envelopes = || vec![Envelope::new("orders.created", "e1", "probe", "created")];

        let slow = Arc::new(SlowHost::default());
        let host = slow_host(&slow).await;
        let close_on_arrival = async {
            slow.arrived.notified().await;
            host.close();
        };
        let background = Context::builder().build();
        let (invoked, ()) = tokio::join!(host.invoke(&background, "orders.get", Vec::new()), close_on_arrival);
        let invoked = invoked.unwrap_err();
        assert_eq!((keyed(&invoked), reason(&invoked)), (unavailable.clone(), Value::from("Unavailable: the host client is closed")));
        // 之后的回调不发请求；重复关闭什么都不做
        host.close();
        let published = host.publish(&Context::builder().build(), envelopes()).await;
        assert_eq!(published.iter().map(|result| keyed(result.as_ref().unwrap_err())).collect::<Vec<_>>(), vec![unavailable.clone()]);
        assert_eq!(slow.received.load(Ordering::SeqCst), 1);

        // 截止时间与关闭同时：按 DeadlineExceeded
        let slow = Arc::new(SlowHost::default());
        let host = slow_host(&slow).await;
        let ctx = Context::builder().timeout(Duration::from_secs(60)).build();
        let end_on_arrival = async {
            slow.arrived.notified().await;
            ctx.fire_deadline_now();
            host.close();
        };
        let (published, ()) = tokio::join!(host.publish(&ctx, envelopes()), end_on_arrival);
        let timeout = (ERROR_CODE_DEADLINE_EXCEEDED.to_owned(), Some(MESSAGE_DEADLINE_EXCEEDED.to_owned()));
        assert_eq!(published.iter().map(|result| keyed(result.as_ref().unwrap_err())).collect::<Vec<_>>(), vec![timeout]);

        // 调用方取消与关闭同时：按「Cancelled，取消信号已触发」
        let slow = Arc::new(SlowHost::default());
        let host = slow_host(&slow).await;
        let token = CancellationToken::new();
        let ctx = Context::builder().cancellation(&token).build();
        let end_on_arrival = async {
            slow.arrived.notified().await;
            token.cancel();
            host.close();
        };
        let (invoked, ()) = tokio::join!(host.invoke(&ctx, "orders.get", Vec::new()), end_on_arrival);
        assert_eq!(keyed(&invoked.unwrap_err()), (ERROR_CODE_CANCELLED.to_owned(), Some(MESSAGE_CANCELLED.to_owned())));

        // 没有端点是发出之前的第一项，已关闭是发出这一步：先报没有端点
        let grants = Arc::new(Grants::new(Vec::new()));
        let nowhere = Host::new(None, "probe.plugin", "token", grants, Arc::default()).unwrap();
        nowhere.close();
        let invoked = nowhere.invoke(&Context::builder().build(), "orders.get", Vec::new()).await.unwrap_err();
        assert_eq!((keyed(&invoked), reason(&invoked)), (unavailable, Value::from(REASON_NO_ENDPOINT)));
    }

    #[test]
    fn tenants_are_counted_per_call() {
        let tenants = Arc::new(Tenants::default());
        let first = tenants.enter(Some("t1"));
        let second = tenants.enter(Some("t1"));
        let none = tenants.enter(None);
        assert!(tenants.contains("t1") && !tenants.contains("t2"));
        drop(first);
        assert!(tenants.contains("t1"));
        drop((second, none));
        assert!(!tenants.contains("t1"));
        assert!(tenants.lock().is_empty());
    }

    #[test]
    fn permissions_need_both_declaration_and_grant() {
        let grants = Grants::new(vec![PERMISSION_PIPELINE.to_owned()]);
        assert!(!grants.allows(PERMISSION_PIPELINE), "nothing is granted before Configure");
        grants.grant(vec![PERMISSION_PIPELINE.to_owned(), PERMISSION_MESSAGING.to_owned()]);
        assert!(grants.allows(PERMISSION_PIPELINE));
        assert!(!grants.allows(PERMISSION_MESSAGING), "a grant beyond the declaration does not count");
    }

    /// 回放向量 `plugin/callback-status.json` 的全部用例（含上下文已取消的）；经假的宿主端到端的回放在 `tests/plugin.rs`。
    #[test]
    fn callback_statuses_follow_the_vectors() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/spec/conformance/vectors/plugin/callback-status.json");
        let text = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("cannot read {path}: {error}; run `git submodule update --init`"));
        let vectors: Value = serde_json::from_str(&text).unwrap();
        let (plugin, operation) = (vectors["pluginId"].as_str().unwrap(), vectors["operation"].as_str().unwrap());
        for case in vectors["cases"].as_array().unwrap() {
            let rpc = match case["rpc"].as_str().unwrap() {
                "invoke" => Rpc::Invoke(operation),
                "publish" => Rpc::Publish,
                other => panic!("unknown rpc {other}"),
            };
            let code = Code::from_i32(i32::try_from(case["statusCode"].as_i64().unwrap()).unwrap());
            assert_eq!(status_reason(code, "").trim_end_matches(": "), case["status"].as_str().unwrap(), "{case}");
            let error = callback_failure(rpc, code, case["message"].as_str().unwrap(), case["contextCancelled"].as_bool().unwrap(), plugin);
            assert_eq!((error.code(), error.message_key()), (case["code"].as_str().unwrap(), case["key"].as_str()), "{case}");
            assert_eq!(serde_json::to_value(error.details()).unwrap(), case["details"], "{case}");
        }
        assert_eq!(status_reason(Code::Ok, "x"), "OK: x");
    }

    /// tonic 按截止时间在本端中止调用时以 `Cancelled` 报 `Timeout expired`：先换成 `DeadlineExceeded`（`invocation.md` §5）。
    #[test]
    fn the_library_timeout_is_a_deadline() {
        assert_eq!(standard_code(&tonic::Status::cancelled(tonic::TimeoutExpired(()).to_string())), Code::DeadlineExceeded);
        assert_eq!(standard_code(&tonic::Status::cancelled("Timeout expired")), Code::DeadlineExceeded);
        assert_eq!(standard_code(&tonic::Status::cancelled("the stream was reset")), Code::Cancelled);
        assert_eq!(standard_code(&tonic::Status::unavailable("Timeout expired")), Code::Unavailable);
    }
}
