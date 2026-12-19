//! 子进程执行器：用户环境变量、Python 虚拟环境、插件运行时依次叠在系统执行器上。

use super::*;

/// 工具子进程的执行环境：会话的 venv + 生效插件的运行时注入。两者都是
/// 每轮现算的，一起传给 `build_scheduler`。
pub(super) struct ExecEnv<'a> {
    pub(super) python_venv: Option<&'a str>,
    pub(super) plugins: &'a crate::plugins::Runtime,
}

/// 往 `spec` 的 PATH 前面接上几个目录。
///
/// `ProcessSpec.env` 的语义是"覆盖这几个、其余继承"（见
/// `SystemProcessRunner`），所以 PATH 必须拼完整：已经有人设过就在那份前面
/// 接，没有就从宿主当前的 PATH 接。
///
/// `[约束]` 必须是"接"而不是"没有才设"。venv 和插件两层装饰器都要改
/// PATH，谁先跑取决于装配顺序 —— 用"没有才设"的话，先跑的那层会把后跑的
/// 那层整个吞掉，表现是设了 venv 就找不到 soffice（或者反过来）。
/// 把 `base`（真正起进程的那个）一层层包成本轮要用的执行器。
///
/// 单独提出来是为了**顺序能被测到**。这条链上每一层的位置都有过一次
/// 真实的 bug，而三种错法全部编译得过、也全部静默：
///
/// - 沙箱装在最外层 → Windows 上 `WinSandbox::run` 用受限令牌自己调
///   `CreateProcessAsUserW`，**根本不会调 inner**，于是下面两层改环境
///   变量的装饰器一个都跑不到。表现是"一开沙箱（默认开），会话设的 venv
///   和插件静默失效，python 拿到的是系统那个"。所以沙箱贴最里层 ——
///   它替换的是"最终由谁起进程"，不是"跑什么"。
/// - venv 装在插件外层 → [`prepend_path`] 是往**队首**插，而外层先跑，
///   所以后跑的排在前面。venv 在外的话插件的目录会盖在用户显式选的
///   venv 前面，一句 `python3 manage.py` 就拿到包里那份、找不到项目依赖。
///
/// 结论：`用户环境变量 → 插件 → venv → 沙箱 → base`，从外到里。用户环境
/// 变量在最外层：每层都是"没设过才设"，外层先跑，所以用户在设置里配的
/// 值赢过插件声明的同名默认值 —— 显式配置该是最终说了算的那份。
pub(super) fn process_chain(
    base: Arc<dyn riot_protocol::tool::ProcessRunner>,
    sandbox: Option<Arc<riot_runtime::ActiveSandbox>>,
    python_venv: Option<&str>,
    plugins: &crate::plugins::Runtime,
) -> Arc<dyn riot_protocol::tool::ProcessRunner> {
    let proc: Arc<dyn riot_protocol::tool::ProcessRunner> = match sandbox {
        Some(sb) => Arc::new(riot_runtime::SandboxedRunner::new(base, sb)),
        None => base,
    };
    let proc: Arc<dyn riot_protocol::tool::ProcessRunner> = match python_venv {
        Some(v) => Arc::new(VenvRunner::new(v, proc)),
        None => proc,
    };
    let proc: Arc<dyn riot_protocol::tool::ProcessRunner> =
        if plugins.env.is_empty() && plugins.path_dirs.is_empty() {
            proc
        } else {
            Arc::new(PluginRunner::new(plugins, proc))
        };
    Arc::new(UserEnvRunner::new(proc))
}

/// 给工具子进程注入「设置 → 环境变量」里的变量（API key、密码……）。
///
/// 每次起进程现读那张表（`riot_tools::user_env`），不在装配时抄一份：
/// 跑轮中经 `RequestEnv` 表单填的值，模型的下一条命令就要用上。
///
/// 值只进子进程环境，不进上下文；子进程把它打印出来时由出口遮蔽兜住
/// （见 riot-tools 的 scheduler::redact）。工具自己显式设的同名变量优先。
pub(crate) struct UserEnvRunner {
    inner: Arc<dyn riot_protocol::tool::ProcessRunner>,
}

impl UserEnvRunner {
    pub(crate) fn new(inner: Arc<dyn riot_protocol::tool::ProcessRunner>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl riot_protocol::tool::ProcessRunner for UserEnvRunner {
    async fn run(
        &self,
        mut spec: riot_protocol::tool::ProcessSpec,
        cancel: CancellationToken,
    ) -> std::io::Result<riot_protocol::tool::ProcessOutput> {
        for (k, v) in riot_tools::user_env::snapshot() {
            if !spec.env.iter().any(|(e, _)| *e == k) {
                spec.env.push((k, v));
            }
        }
        self.inner.run(spec, cancel).await
    }
}

pub(super) fn prepend_path(spec: &mut riot_protocol::tool::ProcessSpec, dirs: &[std::path::PathBuf]) {
    if dirs.is_empty() {
        return;
    }
    let sep = if cfg!(windows) { ';' } else { ':' };
    let mut head = dirs
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(&sep.to_string());

    match spec.env.iter_mut().find(|(k, _)| k == "PATH") {
        Some((_, existing)) => {
            head.push(sep);
            head.push_str(existing);
            *existing = head;
        }
        None => {
            if let Ok(host) = std::env::var("PATH") {
                head.push(sep);
                head.push_str(&host);
            }
            spec.env.push(("PATH".to_owned(), head));
        }
    }
}

/// 给工具子进程注入 Python 虚拟环境的 ProcessRunner。
pub(super) struct VenvRunner {
    pub(super) inner: Arc<dyn riot_protocol::tool::ProcessRunner>,
    pub(super) bin: std::path::PathBuf,
    pub(super) venv: String,
}

impl VenvRunner {
    fn new(venv: &str, inner: Arc<dyn riot_protocol::tool::ProcessRunner>) -> Self {
        Self {
            inner,
            bin: std::path::Path::new(venv).join(if cfg!(windows) { "Scripts" } else { "bin" }),
            venv: venv.to_owned(),
        }
    }
}

#[async_trait::async_trait]
impl riot_protocol::tool::ProcessRunner for VenvRunner {
    async fn run(
        &self,
        mut spec: riot_protocol::tool::ProcessSpec,
        cancel: CancellationToken,
    ) -> std::io::Result<riot_protocol::tool::ProcessOutput> {
        // 工具自己显式设的同名变量优先。
        if !spec.env.iter().any(|(k, _)| k == "VIRTUAL_ENV") {
            spec.env.push(("VIRTUAL_ENV".to_owned(), self.venv.clone()));
        }
        prepend_path(&mut spec, std::slice::from_ref(&self.bin));
        self.inner.run(spec, cancel).await
    }
}

/// 给工具子进程接上生效插件的运行时：`bin/`、`dev.riot.pathPrepend` 声明的
/// 目录进 PATH，`dev.riot.env` 进环境。
///
/// 做成装饰器而不是在 `SystemProcessRunner` 里判断：和 venv、沙箱是同一类
/// 正交关注点，而"没装插件"这条路径上一行相关代码都不会跑到。
///
/// `[约束]` 进 PATH 的只有插件**声明**的目录。文档插件故意把 `python3`
/// 和 `node` 排除在外（它们在 `bin/override` 之类没声明的目录里）：放进去
/// 的话，用户给会话设了 venv 时一句 `python3 manage.py` 会拿到插件里那份、
/// 找不到项目依赖；为了文档功能弄坏用户原本的 Python 工作流是不划算的。
/// 技能正文里因此写 `$RUNTIME_BIN_DIR/python3`。
pub(super) struct PluginRunner {
    pub(super) inner: Arc<dyn riot_protocol::tool::ProcessRunner>,
    pub(super) env: Vec<(String, String)>,
    pub(super) path_dirs: Vec<std::path::PathBuf>,
}

impl PluginRunner {
    fn new(
        runtime: &crate::plugins::Runtime,
        inner: Arc<dyn riot_protocol::tool::ProcessRunner>,
    ) -> Self {
        Self {
            inner,
            env: runtime.env.clone(),
            path_dirs: runtime.path_dirs.clone(),
        }
    }
}

#[async_trait::async_trait]
impl riot_protocol::tool::ProcessRunner for PluginRunner {
    async fn run(
        &self,
        mut spec: riot_protocol::tool::ProcessSpec,
        cancel: CancellationToken,
    ) -> std::io::Result<riot_protocol::tool::ProcessOutput> {
        for (k, v) in &self.env {
            if !spec.env.iter().any(|(ek, _)| ek == k) {
                spec.env.push((k.clone(), v.clone()));
            }
        }
        prepend_path(&mut spec, &self.path_dirs);
        self.inner.run(spec, cancel).await
    }
}
