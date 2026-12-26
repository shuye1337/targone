# targone v1 设计规范

- 日期：2026-12-26
- 状态：待审阅
- 目标仓库：`d:\project\Rust\targone`

## 1. 目标、非目标与约束

### 1.1 目标
构建一个 Rust 工具 `targone`，通过配置驱动的方式持续控制 Cargo `target/` 目录体积，同时提供两档模式：
- **清理挡（`clean`）**：删除确认过期/孤儿的构建单元与多余增量缓存。无文件系统格式要求，不改变保留文件的任何字节或存储属性，对编译与运行 I/O 无影响。
- **瘦身挡（`slim`）**：在 `clean` 全部步骤基础上，追加内容级硬链接去重与操作系统级透明压缩。运行前自动探测文件系统能力，不支持时优雅跳过并在报告中说明原因。

### 1.2 硬性约束
- 不影响编译结果，不导致活跃构建缓存失效。
- 不修改分发的 `rustc` / `cargo` 二进制。
- 可通过配置文件自动完成瘦身（支持独立 CLI 手动/定时触发，也支持可选 `RUSTC_WRAPPER` 自动触发）。
- 处理后的 `target/` 目录可直接被 `rustc` 与 `rust-analyzer` 读取，无需前置解压步骤。
- 不解析 `.rlib` / `.rmeta` / `.bin` 等编译器私有二进制格式；只要 `target/` 目录布局没有破坏性变更，无需随 `rustc` 小版本升级而改动。
- 编译耗时不能有可感知增加；手动 `clean` / `slim` 执行快速。
- 可组合多种优化策略，且每步均支持 `--dry-run` 预览。

### 1.3 v1 非目标（仅预留扩展边界）
- 跨多个项目 `target/` 的全局内容寻址（CAS）硬链接去重。
- Linux / macOS 的文件系统透明压缩与 reflink（btrfs / zfs / APFS）实现。
- 删除成对存在的 `.rmeta` 文件（与 `.rlib` 并存时，删除 `.rmeta` 在 stable 工具链上会影响 `cargo check` 与 pipelining，v1 默认不触碰）。
- 用户态归档解压（如 zstd 打包后靠编译前 hook 解包）。

---

## 2. 实证依据（`D:\project\Rust\AnyEasier\target`）

在设计前对典型真实项目 `D:\project\Rust\AnyEasier\target` 做了实测（原构建使用 `rustc 1.95.0`，随后用当前 `rustc 1.101.0` 离线重编，耗时 1 分 53 秒）：

| 维度 | 实测结果 | 对设计的影响 |
| --- | --- | --- |
| 逻辑总大小 vs 真实 NTFS 占用（重编前） | 逻辑 **26.05 GB**（38,598 文件），唯一占用 **21.79 GB** | Cargo 已自动硬链接 10,815 个文件（省 4.26 GB）；统计与报告必须按 `FileId` 去重并区分逻辑大小、唯一大小、真实磁盘占用。 |
| `target/` 内未硬链接的完全重复文件（>= 256 KiB） | 仅 **23 组 / 200.76 MB（< 1%）**（主要是 `WebView2LoaderStatic.lib` 与 `cranelift` 生成 `.rs`） | 不能把整文件硬链接去重作为唯一核心手段，它只是 `slim` 挡的辅助收益。 |
| Rust `1.100+` 布局变更 | `rustc 1.101.0` 默认使用 **v2 布局**：`target/<profile>/build/<pkg>/<unit-id>/{fingerprint,out,run}/` | v2 单元高度自包含，原子删除单个 `<unit-id>` 目录即可干净清除全部关联产物；同时需兼容清理 `1.95.0` 遗留的 v1 布局（`deps/`、`.fingerprint/`、`build/<pkg>-<hash>/`）。 |
| 单次 `1.101.0` 全新 `debug` 构建体积 | 约 **2.38 GB**（`build/` 2,189 MB、`incremental/` 194 MB、顶层硬链接 263 MB）；其余 ~20 GB 为旧版本与旧配置残留 | `clean` 挡通过 GC 与孤儿清理回收最大头；`slim` 挡通过 WOF 透明压缩进一步压低活跃的 `.rlib/.rmeta/.pdb/.exe/.dll/.lib`。 |
| 顶层孤儿产物 | [src-tauri/Cargo.toml](file:///D:/project/Rust/AnyEasier/src-tauri/Cargo.toml#L9-L13) 将 `crate-type` 改为 `["rlib"]` 后，旧的 `debug/anyeasier_lib.lib`（2.33 GB）与 `.pdb`（287 MB）仍残留 | `gc` 必须包含顶层孤儿产物检测。 |
| `incremental/` 膨胀 | 原目录 **3.91 GB**，包含过期 hash 目录及同目录下多个 `s-*` session（如两个各 93.2 MB 的 session） | `incremental` 裁剪是独立且高收益的 `clean` 步骤。 |
| `fingerprint/*.json` 与 `.rustc_info.json` | `.rustc_info.json` 的 `rustc_fingerprint` 与 `lib-*.json` 内的 `rustc` 整数值算法不同（实测分别是 `16890630253120852739` 与 `7049042624395041251`） | 无账本模式下不能直接比对这两个数值；必须靠账本记录的真实 `rustc -vV` 或同 profile 内的 `rustc` 哈希分组 + 宽限期判定。 |
| `build` 输出指纹 | v2 `fingerprint/lib-*.json` 中可见 `"fingerprint":"mtime"` | `dedup` 硬链接会共享 inode 的 `mtime`，必须执行严格的 `mtime` 安全不变量。 |

---

## 3. 总体架构与模块边界

v1 采用**单 Cargo crate**（同时暴露 library 模块供测试复用，以及两个轻量二进制入口：`targone` 与 `targone-wrap`）。

```text
targone/
├── Cargo.toml                  # [[bin]] targone, [[bin]] targone-wrap, [lib] targone
└── src/
    ├── lib.rs                  # 管道编排入口 run_pipeline()
    ├── main.rs                 # targone CLI 入口（兼容 cargo targone）
    ├── bin/targone-wrap.rs     # RUSTC_WRAPPER 极薄入口（调用 wrapper::run()）
    ├── cli.rs                  # 参数解析与输出格式化（文本 / JSON）
    ├── config.rs               # 配置结构、默认项、层级合并与向上发现
    ├── model.rs                # Mode, TargetLayout, UnitRecord, PassPlan, PassReport, FsCapabilities
    ├── ledger.rs               # target/.targone/ 账本读写、缓存与原子压缩
    ├── scanner.rs              # v2 / v1 / mixed 布局扫描与指纹宽容解析
    ├── wrapper.rs              # rustc 参数提取、透传执行、记账与后台自动触发
    ├── passes/
    │   ├── mod.rs              # Pass trait (plan / apply)
    │   ├── gc.rs               # Unit & Orphan GC（clean + slim）
    │   ├── incremental.rs      # Incremental 目录与多余 session 裁剪（clean + slim）
    │   ├── dedup.rs            # 内容寻址硬链接去重 + ContentStore trait（仅 slim）
    │   └── compress.rs         # OS 透明压缩调用（仅 slim）
    └── platform/
        ├── mod.rs              # Compressor, FsProbe trait 与通用辅助
        ├── windows.rs          # Win32 FileId / GetCompressedFileSizeW / NTFS WOF
        └── unix.rs             # Unix dev+ino FileId / 硬链接探测 / no-op Compressor
```

### 3.1 数据流
```text
Config + TargetDir
    → FsProbe（探测硬链接/透明压缩能力与唯一文件计数基准）
    → Scanner（识别 v1/v2/mixed 布局与 unit 元数据）+ 可选 Ledger
    → Pass 管道：
        clean: gc → incremental
        slim:  gc → incremental → dedup → compress
      每个 Pass 先执行 plan() 生成确定性动作列表：
        - dry-run：零写入，仅输出计划与估算
        - apply：校验锁后执行，单项失败记入 skipped
    → AggregateReport（逻辑大小、唯一大小、真实磁盘占用、回收量、跳过统计、耗时）
```

### 3.2 关键 Trait 边界
- `Pass`：`fn name(&self) -> &'static str`、`fn plan(&self, ctx: &ScanContext, cfg: &Config) -> PassPlan`、`fn apply(&self, plan: &PassPlan, ctx: &ApplyContext) -> PassReport`。
- `FsProbe`：查询文件系统能力（`supports_hardlinks`、`supports_transparent_compression`、`fs_name`）、文件元信息（`FileId`、`link_count`、`logical_size`、`allocated_size`、`is_compressed`、`mtime`）。
- `Compressor`：`fn capabilities(&self, dir: &Path) -> CompressionCapability`、`fn compress_file(&self, path: &Path, algo: CompressionAlgo) -> CompressOutcome`（返回 `Compressed { before, after }` / `AlreadyCompressed` / `Skipped { reason }`）。
- `ContentStore`（位于 `passes/dedup.rs`）：v1 提供 `IntraTargetStore`（仅在同一 `target/` 内查找与链接）；未来可扩展 `SharedCasStore` 以支持跨项目共享硬链接。

---

## 4. 核心判定规则与安全不变量

### 4.1 并发安全
- `apply()` 操作某个 profile（如 `target/debug`、`target/release`、`target/<triple>/release`）前，先尝试非阻塞获取该 profile 的 `.cargo-lock`（若文件存在）。获取失败说明 `cargo` 或 `rust-analyzer` 正在使用该 profile，直接跳过整个 profile 并写入 `skipped`。
- 操作 `incremental/<crate>-<hash>/` 时，额外检查其下各 `s-*.lock` 是否可非阻塞获取；被占用则跳过该目录。
- 所有写入严格限定在 `target/` 目录内，不会触碰源码、Cargo 全局缓存或系统工具链。
- `--dry-run` 严格保证零文件系统写入（不创建 `target/.targone/` 或任何临时文件）。

### 4.2 可选轻量账本 `target/.targone/`
仅在启用 `targone-wrap` 时产生，由以下文件组成：
- `ledger.jsonl`：追加写入（append-only）的记录流，每条记录仅含稳定 `rustc` CLI 信息：
  - `ts`: Unix 秒级时间戳
  - `rustc_id`: 真实 `rustc -vV` 首行与 commit-hash 摘要
  - `profile`: 由 `--out-dir` 相对 `target/` 解析出的 profile 标识（如 `debug`、`release`、`wasm32-unknown-unknown/release`）
  - `unit_dir`: 在 v2 布局下，若 `--out-dir` 匹配 `.../build/<pkg>/<unit-id>/out`，记录其父目录 `.../build/<pkg>/<unit-id>`
  - `out_dir`: 原始 `--out-dir`
  - `incremental_dir`: 若存在 `-C incremental=<dir>`，记录该路径
  - `extern_paths`: 所有 `--extern <name>=<path>` 的产物路径。**即使某依赖命中缓存未被本次重新编译，只要被上层 crate 引用，它及其所在 unit 目录也会被标记为活跃**
  - `extra_live_dirs`: 若存在 `OUT_DIR` 环境变量或 `-L` 指向 `target/` 内的 `build/<pkg>/<unit-id>/out` 目录，一并记录其所属 unit 目录，保证 `build-script-run` 与 `build-script-build` 单元不会被误删
- `rustc-cache.json`：按 `(rustc_exe_path, file_size, mtime)` 缓存 `rustc -vV` 输出，避免每次调用子进程。
- `last-auto-run`：记录上次自动触发时间戳，用于冷却去抖。

规则：
- `rustc` 探测型调用（`-vV`、`--version`、`--print`、输入为 `-` 等）直接透传，不记账。
- `ledger.jsonl` 超过 4 MiB 或行计数过大时，由 `clean` / `slim` 的 `apply()` 收尾阶段在持有 `.targone` 锁的情况下做去重压缩（保留每个 unit / extern / profile 最新状态，临时文件 + 原子 rename）。
- 账本缺失、为空或存在损坏行时，跳过坏行或整体回退到无账本扫描模式，不中断执行、不导致编译失败。

### 4.3 `gc` Pass（`clean` + `slim`）
扫描时识别每个 profile 目录的布局：`V2`（存在 `build/<pkg>/<unit-id>/{fingerprint,out}`）、`V1`（存在 `deps/` 与 `.fingerprint/`）、`Mixed`（两者并存）。

1. **v2 单元清理（`build/<pkg>/<unit-id>/`）**：
   - 每个 profile 独立评估，互不影响（保留活跃的 `debug`、`release`、交叉编译 target）。
   - **有账本模式**：
     - 活跃集合 = 最近一次或 `stale_toolchain_grace_days` 内被直接编译的 `unit_dir` ∪ 被任何活跃编译 `--extern` 引用的路径所属 `unit_dir` ∪ 与活跃 `build-script-run` 对应的 `build-script-build` 单元。
     - 对某 `(profile, rustc_id)`，若 `rustc_id` 不在当前可探测到的已安装工具链集合中（通过 `rustup toolchain list` / 当前 `rustc -vV` 获取；若探测失败则跳过工具链卸载判定，绝不误删），则属于已卸载工具链产物，在满足宽限期（或显式 `--drop-old-rustc`）后标记删除。
     - 不在活跃集合且超过 `max_age_days`（或同一 `(profile, pkg, crate_type)` 已有更新活跃构建且旧单元超过 `stale_toolchain_grace_days`）的 unit 目录整体原子删除。
   - **无账本回退模式**：
     - 宽容读取 `fingerprint/*.json`（忽略未知字段），提取 `rustc` 整数、`profile`、`invoked.timestamp` 与目录内文件最新 `mtime`。
     - 绝不直接将 `fingerprint/*.json` 的 `rustc` 整数与 `.rustc_info.json` 的 `rustc_fingerprint` 做等值比对。
     - 仅在同 `(profile)` 内按 `rustc` 整数分组：保留最近使用的 `rustc` 组；其余组若超过 `stale_toolchain_grace_days`（默认 7 天，或显式传入 `--drop-old-rustc`）则标记删除。
     - 任意超过 `max_age_days`（默认 30 天）未使用的 unit 目录标记删除。
2. **遗留 v1 布局清理**：
   - 仅当同 profile 内已检测到 `V2` 单元且 `gc.clean_legacy_layout = true` 时启用。
   - 默认在 v1 产物最新 `mtime` 超过 `stale_toolchain_grace_days` 后，将旧 `deps/`、`.fingerprint/`、以及直接位于 `build/` 下命名符合 `<pkg>-<16hex>`（非 v2 两级 `<pkg>/<unit-id>`）的目录标记为 `LegacyV1` 清理；传入 `--force-legacy` 时忽略宽限期直接清理。
   - 删除 v1 目录前，若发现 profile 顶层存在与 v1 文件共享 `FileId` 的硬链接，记录其路径以便同步进入孤儿检查。
3. **顶层孤儿产物清理（`gc.clean_orphans = true`）**：
   - 扫描 `target/<profile>/` 顶层的构建输出文件（`.exe`、`.dll`、`.lib`、`.pdb`、`.rlib`、`.d`、`.exp`、`.so`、`.dylib`）。
   - 满足以下任一条件时标记为孤儿：
     - 其 `link_count == 1` 且在同 profile 的任何活跃 v2 unit `out/`（及保留的 v1 `deps/`）中找不到对应活跃输出，且其 `mtime` 超过 `stale_toolchain_grace_days`；
     - 或同名 crate 在活跃 unit 中仅产出其他 `crate-type`（例如仅剩 `rlib` 而顶层仍残留更老的 `.lib` / `.dll` / `.pdb`），且旧文件不与任何活跃 unit 共享 `FileId`、亦未在最近账本中出现。
   - 特别保护：若某顶层 `.exe` / `.dll` 的 `mtime` 新于或等于对应 crate 最新构建时间且处于活跃 profile 内，默认保留，避免误删用户手动依赖的最终产物。

### 4.4 `incremental` Pass（`clean` + `slim`）
- 作用域：`target/<profile>/incremental/<crate>-<hash>/`。
- **目录级清理**：当账本标记该目录所属构建已过期，或目录内所有文件最新 `mtime` 超过 `max_age_days`（且无活跃锁）时，整体删除。
- **Session 级裁剪**：对保留的目录，若 `s-*` 子目录数量 > `incremental.keep_sessions`（默认 1）：
  - 仅在最新 `s-*` 目录已完整落盘（存在非空的 `dep-graph.bin`、`query-cache.bin`、`work-products.bin`）且对应目录没有任何被占用的 `s-*.lock` 时，按修改时间从旧到新删除多余的旧 `s-*` 目录及其对应 `.lock` 文件。
- 默认绝不删除任何成对的 `.rmeta` 文件。

### 4.5 `dedup` Pass（仅 `slim`）
- 运行前检查 `FsCapabilities.supports_hardlinks`，不支持则直接跳过并记录原因。
- 候选筛选：
  - 排除 `.lock`、`incremental/`、`fingerprint/`、`.targone/`、`.rustc_info.json`、`CACHEDIR.TAG`。
  - 排除小于 `dedup.min_size_bytes`（默认 `262144`，即 256 KiB）的文件。
  - 按 `FileId` 去重，已共享同一 `FileId` 的文件不会重复计入或处理。
- 查重流水线：
  1. 按 `logical_size` 分组，丢弃单文件组。
  2. 计算 64 KiB 头 + 64 KiB 尾快速 BLAKE3 哈希分组，丢弃单文件组。
  3. 计算全量 BLAKE3 哈希，得到字节完全一致的候选组。
- **`mtime` 安全不变量**：
  - 硬链接共享同一个 inode 的 `mtime`，而 Cargo 依赖 `mtime` 做指纹判定。
  - 当 `dedup.strict_mtime = true`（默认）时：同组内若两文件 `mtime` 不同，且任一文件路径出现在任何活跃 `.d` / `fingerprint/` 依赖引用中，则跳过替换并计入 `skipped_mtime_mismatch`；若 `mtime` 相同，或双方均为未被指纹引用的输出副本（如 `build/*/out/` 下未被引用的静态资源/历史副本），才执行硬链接。
- 原子替换：在目标文件同目录创建临时硬链接（如 `.targone-hl-<pid>-<seq>`），再原子 `rename` 覆盖目标文件（Windows 上使用带替换语义的重命名）；任何步骤失败即删除临时硬链接，原文件不受影响。

### 4.6 `compress` Pass（仅 `slim`）
- 运行前检查 `FsCapabilities.supports_transparent_compression`：
  - Unix v1 返回不支持，优雅跳过并写入报告。
  - Windows 检查目标分区为 NTFS 且支持 WOF 外部支撑压缩（`FSCTL_SET_EXTERNAL_BACKING` / `WOF_PROVIDER_FILE`）；非 NTFS（如 exFAT / FAT32）或无权限时优雅跳过。
- **核心原则**：逐个对已完成写入的文件施加 WOF 压缩，**绝不对目录启用 NTFS 继承压缩属性**，避免新文件编译写入时产生压缩开销。
- 过滤条件：
  - 按 `FileId` 去重，同一硬链接只压缩一次。
  - 跳过小于 `compress.min_size_bytes`（默认 `65536`，即 64 KiB）的文件。
  - 跳过已处于压缩状态的文件（幂等）。
  - 跳过 `.lock`、`.targone/`、`fingerprint/` 及被占用的文件。
  - 对 `incremental/` 下的文件额外要求距离上次写入超过 `compress.min_age_secs`（默认 300 秒），避免高频编辑-编译循环反复压缩/解压。
- 支持算法：`xpress4k`、`xpress8k`（默认，吞吐与压缩率均衡）、`xpress16k`、`lzx`（最高压缩率，压缩耗时更长）。
- 并发度：`compress.threads = 0` 时取 `clamp(cpu_count / 2, 1, 4)`，避免压满 CPU 影响用户前台任务。
- Windows WOF 错误码（如不可压缩无收益、共享冲突、分区不支持）一律映射为 `Skipped { reason }`，不中断整个 Pass；若压缩后占用未减少则不保留或由系统自动放弃。

---

## 5. 配置规范

### 5.1 加载与合并优先级
从低到高依次覆盖：
1. 程序内置默认值
2. 全局配置：Windows `%APPDATA%\targone\config.toml`；Unix `$XDG_CONFIG_HOME/targone/config.toml` 或 `$HOME/.config/targone/config.toml`
3. 项目级配置：从 `--target-dir` 的父目录（未传时从当前工作目录）向上查找首个 `targone.toml`（止于文件系统根目录）
4. CLI 命令行参数

### 5.2 默认 TOML 结构
```toml
[general]
default_mode = "clean"          # "clean" | "slim"

[gc]
enabled = true
max_age_days = 30
stale_toolchain_grace_days = 7
clean_legacy_layout = true      # v2 存在时清理 v1 遗留（默认仍遵守宽限期）
clean_orphans = true            # 清理顶层孤儿产物

[incremental]
enabled = true
keep_sessions = 1               # 每个 unit 保留最新完整 s-* session 数量

[dedup]
enabled = true                  # 仅在 slim 挡生效
min_size_bytes = 262144         # 256 KiB
strict_mtime = true             # 严格保护被指纹引用的文件 mtime

[compress]
enabled = true                  # 仅在 slim 挡生效
algorithm = "xpress8k"          # "xpress4k" | "xpress8k" | "xpress16k" | "lzx"
min_size_bytes = 65536          # 64 KiB
min_age_secs = 300              # 跳过最近 5 分钟内修改的增量文件
threads = 0                     # 0 = 自动

[auto]
enabled = false                 # 是否由 targone-wrap 自动触发
mode = "clean"                  # "clean" | "slim"
max_size_gb = 8.0               # 唯一占用超过阈值时触发
min_interval_secs = 3600        # 自动触发冷却间隔
spawn_background = true         # 编译进程退出后后台异步执行
```

---

## 6. CLI 与 `RUSTC_WRAPPER` 接口

### 6.1 子命令（`targone`，若 `argv[1] == "targone"` 自动剥离以兼容 `cargo targone`）
- `targone status [--target-dir <path>] [--json]`
  - 纯只读。输出布局类型（`v1`/`v2`/`mixed`）、逻辑大小、唯一大小、真实磁盘占用、文件系统能力、各 profile 构成，以及 `clean` / `slim` 预期可回收与可压缩体积。
- `targone clean [--target-dir <path>] [--dry-run] [--force-legacy] [--drop-old-rustc] [--max-size-check <gb>] [--quiet] [--json]`
  - 执行 `gc` + `incremental`；指定 `--max-size-check` 时，仅当当前唯一占用超过该阈值才执行（供 `targone-wrap` 后台调用）。
- `targone slim [--target-dir <path>] [--dry-run] [--algorithm <alg>] [--force-legacy] [--drop-old-rustc] [--max-size-check <gb>] [--quiet] [--json]`
  - 执行 `gc` + `incremental` + `dedup` + `compress`；指定 `--max-size-check` 时，仅当当前唯一占用超过该阈值才执行。
- `targone init [--global] [--with-wrapper]`
  - 在当前目录（或 `--global` 用户配置目录）生成默认 `targone.toml`；若文件已存在则拒绝覆盖并返回明确提示。
  - `--with-wrapper` 额外输出（不擅自修改已有配置）`.cargo/config.toml` 配置片段：
    ```toml
    [build]
    rustc-wrapper = "targone-wrap"
    ```
- `targone wrap <rustc> [args...]`
  - 手动测试/环境变量用法。

未指定 `--target-dir` 时，按 `CARGO_TARGET_DIR` 环境变量 → 当前目录向上查找 `Cargo.toml` 同级的 `target/` 依次解析。

### 6.2 `targone-wrap` 入口
Cargo 的 `[build] rustc-wrapper` 只接收单个可执行文件路径（不支持带空格的参数串），因此单独编译轻量二进制 `targone-wrap`：
1. 若参数少于 2 个，直接报错退出（非零）。
2. 原样 spawn 传入的 `<rustc>` 及全部后续参数，完整继承 stdin/stdout/stderr。
3. 若为探测型调用，直接返回 `<rustc>` 的退出码。
4. 仅当 `<rustc>` 执行成功（exit code == 0）时，尝试向 `target/.targone/ledger.jsonl` 追加单条记录（由 `--out-dir` 反推 `target/` 目录）。
5. 若 `auto.enabled = true` 且距离 `last-auto-run` 已超过 `auto.min_interval_secs`，先原子更新 `last-auto-run`，再以分离后台进程（`spawn_background = true`）启动 `targone <auto.mode> --target-dir <target> --max-size-check <gb> --quiet`（由后台子进程做唯一大小阈值检查并尝试获取 `.cargo-lock`，若当前仍在编译或未超阈值则立即安静退出）。
6. 记账或拉起后台进程的任何失败都被吞掉（仅当 `TARGONE_DEBUG=1` 时向 stderr 打印诊断），绝不影响编译结果与退出码。

### 6.3 退出码与 JSON 输出
- `0`：正常完成（包含部分文件因被占用/不支持而优雅跳过）。
- `1`：配置错误、参数非法或目标 `target/` 目录不存在。
- `--json` 输出稳定的结构体（包含 `schema_version: 1`、`mode`、`dry_run`、`layout`、`capabilities`、`before`、`after`、`reclaimed_bytes`、`elapsed_ms`、`passes[]` 及其 `actions_count` / `skipped[]`）。

---

## 7. 错误处理原则
- 单文件 I/O 失败（权限不足、共享冲突、杀软扫描占用、路径消失）一律记入对应 Pass 报告的 `skipped` 列表并继续处理其他文件。
- 路径校验：执行删除或替换前强制规范化并确认目标位于解析后的 `target_dir` 之下，杜绝符号链接越界或误删目录外文件。
- 账本损坏：单行 JSON 解析失败直接忽略该行；读写锁冲突直接放弃本次记账。
- `targone-wrap` 对编译流程保持故障隔离：无论内部发生何种非致命错误，都必须完整保留 `rustc` 的输出与退出码。

---

## 8. 测试与验证方案

1. **单元测试（基于 `tempfile` 构造合成目录）**
   - `config`：默认项、全局/项目/CLI 合并优先级、非法字段报错。
   - `scanner`：v2、v1、mixed 三种布局识别，未知 JSON 字段宽容忽略。
   - `ledger`：追加写入、坏行跳过、`--extern` 依赖保活、原子压缩。
   - `gc`：有账本精确回收、无账本回退宽限期、profile 隔离、v1 遗留清理、顶层孤儿检测、`.cargo-lock` 冲突跳过。
   - `incremental`：锁定跳过、未完整落盘的最新 session 保护、多余旧 session 清理。
   - `dedup`：分级哈希查重、同 `FileId` 跳过、`strict_mtime` 保护与放宽、原子替换失败回滚。
   - 路径安全边界：拒绝越界路径、拒绝处理 `target/` 外符号链接目标。
2. **Windows 平台集成测试（`#[cfg(windows)]`）**
   - 真实 NTFS 临时文件执行 WOF 压缩（`xpress8k` 与 `lzx`），校验：压缩后字节完全一致、`mtime` 与 `FileId` 保留、硬链接关系保留、重复压缩幂等返回 `AlreadyCompressed`、随机不可压缩数据优雅跳过。
   - 校验 `GetFileInformationByHandle` / `GetCompressedFileSizeW` 返回的逻辑大小与实际磁盘占用准确。
3. **端到端 Cargo 缓存零失效测试**
   - 构造最小测试 Cargo workspace（含一个库依赖与一个二进制目标）：
     - `cargo build` → `targone clean` → `cargo build`：断言二次构建 0 个 crate 重编（无 `Compiling` 行）。
     - `cargo build` → `targone slim` → `cargo build`：断言二次构建 0 个 crate 重编且可执行文件运行结果一致。
     - 配置 `rustc-wrapper = "targone-wrap"` 执行 `cargo build`：断言 `target/.targone/ledger.jsonl` 包含编译单元与 `--extern` 引用记录；再跑 `targone clean` 与二次 `cargo build` 断言 0 个 crate 重编。
     - 执行 `targone slim` 后修改根 crate 一行代码，验证增量编译正常且产物行为正确。
4. **真实项目基准验证**
   - 先对 `D:\project\Rust\AnyEasier\target` 只读运行 `targone status` 与 `targone clean --dry-run` / `targone slim --dry-run`，输出估算报表。
   - 经用户确认后再实际执行 `clean` 与 `slim`，记录前后唯一大小、真实磁盘占用、耗时，并再次离线运行 `cargo build` 校验零重编。

---

## 9. 未来扩展点（v1 之外）
- 实现 `SharedCasStore`：在同一磁盘卷内跨多个 Rust 项目共享内容寻址硬链接。
- 为 `unix.rs` 增加 Linux btrfs/zfs 与 macOS APFS 透明压缩/克隆后端。
- 提供交互式或可配置的激进策略（如单工具链强制保留、按 profile 上限驱逐）。
