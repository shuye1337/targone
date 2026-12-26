# targone v1 设计规范

- 日期：2026-12-26
- 状态：已按独立审查报告修订，待复审
- 目标仓库：`d:\project\Rust\targone`

## 1. 目标、非目标与约束

### 1.1 目标
构建一个 Rust 工具 `targone`，通过配置驱动的方式持续控制 Cargo `target/` 目录体积，提供两档模式：
- **清理挡（`clean`）**：删除确认过期/孤儿的构建单元与多余增量缓存。无文件系统格式要求，不改变保留文件的任何字节或存储属性，对编译与运行 I/O 无影响。
- **瘦身挡（`slim`）**：在 `clean` 全部步骤基础上，叠加操作系统级透明压缩（Windows NTFS WOF）与可选的内容级硬链接去重（`dedup`，默认关闭、显式开启）。运行前自动探测文件系统能力，不支持时优雅跳过并在报告中说明原因。

### 1.2 硬性约束与性能目标
- 不影响编译结果，不导致活跃构建缓存失效。
- 不修改分发的 `rustc` / `cargo` 二进制。
- 可通过配置文件自动完成瘦身（支持独立 CLI 手动/定时触发，也支持可选 `targone-wrap` 后台自动触发）。
- 处理后的 `target/` 目录可直接被 `rustc` 与 `rust-analyzer` 读取，无需前置解压步骤。
- **明确声明的外部契约依赖**：
  - 不解析 `.rlib` / `.rmeta` / `.bin` 等编译器私有二进制产物格式；
  - 依赖 Cargo 目录布局契约：v2（`build/<pkg>/<unit-id>/{fingerprint,out,run}`）、v1（`deps/`、`.fingerprint/`、`build/<pkg>-<hash>/`）、`incremental/<crate>-<hash>/s-*`、三类锁文件（`.cargo-artifact-lock`、`.cargo-build-lock`、`.cargo-lock`）；
  - 依赖 `fingerprint/*.json` 中的可选字段（`rustc` 整数、`profile` 整数、`deps` 数组）以及 `invoked.timestamp` 的 `mtime`；
  - 降级规则：任意单元缺失预期文件或 JSON 解析失败时，标记为 `Unparsed` 并**保守跳过**，绝不猜测删除。
- **可量化性能目标**：
  - `targone status` / `clean --dry-run` 扫描 ~40k 文件（如 `AnyEasier\target`）：SSD 上 <= 3 秒；
  - `targone-wrap` 对冷编译总耗时的额外开销：<= 5%（在端到端集成测试中实测断言）；
  - Windows `slim` 挡 `XPRESS8K` WOF 聚合吞吐：>= 200 MB/s。
- 管道级 `--dry-run`：严格保证零文件系统写入，逐 Pass 输出计划清单与估算。

### 1.3 v1 非目标（仅预留扩展边界）
- 跨多个项目 `target/` 的全局内容寻址（CAS）硬链接去重。
- Linux / macOS 的文件系统透明压缩与 reflink（btrfs / zfs / APFS）实现。
- 删除成对存在的 `.rmeta` 文件（与 `.rlib` 并存时，删除 `.rmeta` 在 stable 工具链上会影响 `cargo check` 与 pipelining，v1 不触碰）。
- 用户态归档解压（如 zstd 打包后靠编译前 hook 解包）。

---

## 2. 实证依据（`D:\project\Rust\AnyEasier\target` 与 NTFS WOF 实测）

### 2.1 `AnyEasier\target` 盘点与重编对比
原构建使用 `rustc 1.95.0`，随后用当前 `rustc 1.101.0` 离线重编（耗时 1 分 53 秒）：

| 维度 | 实测结果 | 对设计的影响 |
| --- | --- | --- |
| 逻辑总大小 vs 唯一占用（重编前） | 逻辑 **26.05 GB**（38,598 文件），唯一占用 **21.79 GB** | Cargo 已自动硬链接 10,815 个文件（省 4.26 GB）；统计必须按 `FileId` 去重，区分逻辑大小、唯一大小与真实磁盘占用。 |
| `target/` 内未硬链接的完全重复文件（>= 256 KiB） | 仅 **23 组 / 200.76 MB（< 1%）**：其中 `WebView2LoaderStatic.lib` 三架构跨 `debug`/`release` 共 **120.04 MB**（`mtime` 均为 `2006-07-24T01:21:28Z` 且 0 处 `.d` 引用；清理旧 `1.95.0` 后仅剩 ~30 MB）；`cranelift` 生成的 `.rs`（`assembler.rs`/`isle_opt.rs`/`isle_x64.rs`）**`mtime` 均不同且命中 11 处 `.d` 引用** | 严格 `strict_mtime` + `.d` 排除会自动跳过 `cranelift` 生成文件，而 `WebView2LoaderStatic.lib` 在 GC 后仅剩 ~30 MB，证实 `dedup` 保留实现但**默认关闭**合理。 |
| Rust `1.100+` 布局变更 | `rustc 1.101.0` 默认使用 **v2 布局**：`target/<profile>/build/<pkg>/<unit-id>/{fingerprint,out,run}/` | v2 单元高度自包含，原子删除单个 `<unit-id>` 目录即可清除全部关联产物；同时支持清理 `1.95.0` 遗留的 v1 布局。 |
| Cargo `1.101.0` 锁文件实测（`LockFileEx`） | `debug/` 下 `.cargo-artifact-lock`、`.cargo-build-lock`、`.cargo-lock` 三个文件在 `cargo build` 运行期间**全部返回 `err=33`（`ERROR_LOCK_VIOLATION`）**（`len=1` 与 `len=MAX` 均被锁），Cargo 退出后全部立刻解锁。注：`.cargo-lock` 的旧 `mtime` 仅因 Cargo 打开既有空文件未改写时间戳。 | 按固定字典序打开并 `File::try_lock()` 锁定全部三个锁文件与 Cargo 1.95/1.101 并发语义完全对齐。 |
| 单次 `1.101.0` 全新 `debug` 构建体积 | 约 **2.38 GB**（`build/` 2,189 MB、`incremental/` 194 MB、顶层硬链接 263 MB）；其余 ~20 GB 为旧版本与旧配置残留 | `clean` 挡通过 GC 与孤儿清理回收最大头；`slim` 挡通过 WOF 透明压缩进一步压低活跃产物。 |
| 顶层孤儿产物 | [src-tauri/Cargo.toml](file:///D:/project/Rust/AnyEasier/src-tauri/Cargo.toml#L9-L13) 将 `crate-type` 改为 `["rlib"]` 后，旧 `debug/anyeasier_lib.lib`（2.33 GB）与 `.pdb`（287 MB）仍残留 | `gc` 必须包含顶层孤儿产物检测。 |
| `incremental/` 膨胀 | 原目录 **3.91 GB**，含过期 hash 目录及同目录下多个 `s-*` session（如两个各 93.2 MB 的 session） | `incremental` 裁剪是独立且高收益的 `clean` 步骤。 |
| `fingerprint/*.json` 与 `.rustc_info.json` | `.rustc_info.json` 的 `rustc_fingerprint` 与 `lib-*.json` 内 `rustc` 整数算法不同（实测 `16890630253120852739` vs `7049042624395041251`） | 绝不直接比对这两个数值；无账本模式下仅在同 profile 内按 `fingerprint.rustc` 分组。 |

### 2.2 NTFS WOF 透明压缩实测（无需管理员权限）
在临时 NTFS 目录（C 盘与 D 盘均验证通过）拷贝真实 `1.101.0` 产物，直接调用 `FSCTL_SET_EXTERNAL_BACKING`（读写句柄）/ `FSCTL_GET_EXTERNAL_BACKING` / `GetCompressedFileSizeW`：

| 文件 | 逻辑大小 | `XPRESS4K` (`0`) | `XPRESS8K` (`2`) | `XPRESS16K` (`3`) | `LZX` (`1`) | 校验 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `sample.rlib` | 53.18 MB | 13.00 MB (24.4%, 80 ms) | 9.49 MB (17.8%, 65 ms) | **7.59 MB (14.3%, 52 ms)** | 5.08 MB (9.6%, 977 ms) | SHA-256 / `mtime` / `FileId` / `links` 全不变 |
| `sample.rmeta`（硬链接 `links=2`） | 1.47 MB | — | 0.68 MB (46.4%, 3 ms) | — | 0.52 MB (35.2%, 36 ms) | 硬链接保留，另一端同步反映压缩大小 |
| `sample.pdb` | 100.14 MB | — | 35.64 MB (35.6%, 124 ms) | — | 22.00 MB (22.0%, 2312 ms) | 全不变 |
| `sample.exe` | 52.19 MB | — | 20.23 MB (38.8%, 78 ms) | — | 13.19 MB (25.3%, 1251 ms) | 全不变 |
| `random.bin`（不可压缩） | 10.00 MB | — | `err=344`，原样保留 | — | `err=344`，原样保留 | `wof=False`，全不变 |

实测结论：
- `mtime`、`FileId`、`NumberOfLinks` 和逻辑字节内容 100% 保持不变（不扰动 GC 的 `mtime` 判定与硬链接）。
- `GetCompressedFileSizeW` 准确返回 WOF 压缩后字节数；但 WOF 不置位 `FILE_ATTRIBUTE_COMPRESSED`（属性仍为 `0x20`），因此探测“是否已 WOF 压缩”须走 `FSCTL_GET_EXTERNAL_BACKING`（未压缩返回 `err=342` `ERROR_OBJECT_NOT_EXTERNALLY_BACKED`）。
- 不可压缩文件由内核自动拒绝（`err=344` `ERROR_COMPRESSION_NOT_BENEFICIAL`），无需调用 `FSCTL_DELETE_EXTERNAL_BACKING` 手动回滚。
- 枚举值非单调递增，必须使用命名常量：`XPRESS4K = 0`、`LZX = 1`、`XPRESS8K = 2`、`XPRESS16K = 3`。
- `FSCTL_SET_EXTERNAL_BACKING` 必须以读写句柄打开文件（只读句柄返回 `err=5`）。
- D 盘同为 NTFS，实测 `XPRESS8K` 正常生效（`sample.rmeta` 3 ms、`shaEq=True`）。

---

## 3. 总体架构与模块边界

v1 采用**单 Cargo crate**（同时暴露 library 模块与两个二进制入口：`targone` 与 `targone-wrap`）。

```text
targone/
├── Cargo.toml                  # [[bin]] targone, [[bin]] targone-wrap, [lib] targone
└── src/
    ├── lib.rs                  # 管道编排入口 run_pipeline()
    ├── main.rs                 # targone CLI 入口（兼容 cargo targone）
    ├── bin/targone-wrap.rs     # RUSTC_WRAPPER 极薄入口（调用 wrapper::run()）
    ├── cli.rs                  # 参数解析、交互确认与输出格式化（文本 / JSON）
    ├── config.rs               # 配置结构、默认项、层级合并与 workspace 根发现
    ├── model.rs                # Mode, TargetLayout, ProfileId, UnitRecord, PassPlan, PassReport
    ├── ledger.rs               # target/.targone/ 账本读写与原子压缩
    ├── scanner.rs              # profile 发现、v2/v1/mixed 布局扫描与宽容指纹解析
    ├── wrapper.rs              # rustc 参数提取、透传执行、记账与分离后台触发
    ├── passes/
    │   ├── mod.rs              # Pass trait (plan / apply)
    │   ├── gc.rs               # Unit & Orphan GC（clean + slim）
    │   ├── incremental.rs      # Incremental 目录与多余 session 裁剪（clean + slim）
    │   ├── dedup.rs            # 可选内容寻址硬链接去重 + ContentStore trait（slim，默认关）
    │   └── compress.rs         # OS 透明压缩调用（slim）
    └── platform/
        ├── mod.rs              # Compressor, FsProbe trait 与通用辅助
        ├── windows.rs          # Win32 FileId / GetCompressedFileSizeW / NTFS WOF / detached spawn
        └── unix.rs             # Unix dev+ino FileId / 硬链接探测 / no-op Compressor
```

### 3.1 数据流
```text
Config + WorkspaceRoot + TargetDir
    → FsProbe（探测硬链接/透明压缩能力与唯一文件计数基准）
    → Scanner（按 §4.3 枚举 profile、识别 v1/v2/mixed 与 unit 元数据）+ 可选 Ledger
    → Pass 管道：
        clean: gc → incremental
        slim:  gc → incremental → compress → dedup（仅 dedup.enabled = true 或 --with-dedup 时执行）
      每个 Pass 先执行 plan() 生成确定性动作列表（按 category 分类）：
        - dry-run：零写入，输出各 Pass 分类清单与估算
        - 交互确认（仅 TTY 且未传 --yes / --quiet）：展示分类汇总后询问 [y/N]
        - apply：持锁后执行，单项失败记入 skipped
    → AggregateReport（逻辑大小、唯一大小、真实磁盘占用、回收量、跳过统计、耗时）
```

> 说明：`compress` 排在 `dedup` 之前，确保优先取得已实测的高收益低风险压缩结果；即使 `dedup` 关闭或因失败关闭条件跳过，也不影响 `compress`。

### 3.2 关键 Trait 边界
- `Pass`：`fn name(&self) -> &'static str`、`fn plan(&self, ctx: &ScanContext, cfg: &Config) -> PassPlan`、`fn apply(&self, plan: &PassPlan, ctx: &ApplyContext) -> PassReport`。
- `FsProbe`：查询 `FsCapabilities`（`supports_hardlinks`、`supports_transparent_compression`、`fs_name`）及文件元信息（`FileId`、`link_count`、`logical_size`、`allocated_size`、`wof_backed`、`mtime`）。
- `Compressor`：`fn capabilities(&self, dir: &Path) -> CompressionCapability`、`fn compress_file(&self, path: &Path, algo: CompressionAlgo) -> CompressOutcome`（`Compressed { before, after }` / `AlreadyCompressed` / `Skipped { reason }`）。
- `ContentStore`（`passes/dedup.rs`）：v1 提供 `IntraTargetStore`；预留未来 `SharedCasStore` 扩展边界。

---

## 4. 核心判定规则与安全不变量

### 4.1 并发锁协议（对齐 Cargo 1.95 与 1.100+）
- 使用 Rust 标准库 `std::fs::File::try_lock()`（Rust 1.89+ 已稳定，不引入 `fs2`）。
- `--dry-run` 与 `status` **绝不创建或锁定任何文件**（纯只读）。
- `apply()` 操作某 profile 目录前，按固定字典序打开并尝试非阻塞独占锁定全部三个锁文件（不存在时先创建，保持句柄打开直到该 profile 所有 Pass 完成）：
  1. `.cargo-artifact-lock`
  2. `.cargo-build-lock`
  3. `.cargo-lock`
  任一锁获取失败说明 `cargo` 或 `rust-analyzer` 正在使用该 profile，立即释放已获取锁、跳过整个 profile 并写入 `skipped`。
- 操作 `incremental/<crate>-<hash>/` 时，逐个对该目录下所有 `s-*.lock` 以 `OpenOptions::read(true).write(true)` 打开并 `try_lock()`；任一锁失败即跳过该目录。删除旧 `s-*` session 目录前保持相应句柄校验无冲突，仅在确定删除该旧 session 的 `.lock` 文件前释放该句柄。
- 路径安全：所有删除/替换前规范化并校验目标位于规范化后的 `target_dir` 之下，拒绝符号链接越界。

### 4.2 可选轻量账本 `target/.targone/`
仅在启用 `targone-wrap` 时产生：
- `rustc-cache.json`（**仅缓存非 proxy 的真实 rustc 路径**）：
  - 实测在常规 `cargo build` 与 `cargo +stable build` 下，Cargo 传给 `RUSTC_WRAPPER` 的 `argv[1]` 已是真实工具链二进制（如 `...\.rustup\toolchains\stable-x86_64-pc-windows-msvc\bin\rustc.exe`），而非 `%CARGO_HOME%\bin\rustc.exe` proxy。
  - 若 `argv[1]` **不**位于 `CARGO_HOME/bin` 内（经 `canonicalize` 比较，防止软链接/硬链接 alias 与盘符大小写差异），按 `(canonical_rustc_path, file_size, mtime, RUSTUP_TOOLCHAIN)` 缓存 `<rustc> -vV` 结果，整个冷编译仅需调用 1 次（实测真实路径 `rustc -vV` 约 25.5 ms，proxy 约 40.7 ms；578 单元项目下避免重复 ~15 s 串行开销）。缓存写入采用临时文件 + 原子 rename；并发读写冲突时直接回退执行 `<rustc> -vV`。
  - 若检测到 `argv[1]` 可能是 rustup proxy（位于 `CARGO_HOME/bin` 或未能确认），跳过缓存直接执行 `<rustc> -vV`，彻底杜绝 proxy 串号。
- `ledger.jsonl`：追加写入（append-only），每条记录含：
  - `ts`: Unix 秒级时间戳
  - `rustc_id`: 真实 `(release, commit-hash, host)` 字符串
  - `profile_id`: 由 `--out-dir` 相对 `target/` 解析（规范化为 POSIX `/` 分隔）
  - `unit_dir`: 若 `--out-dir` 匹配 `<target>/<profile_id>/build/<pkg>/<unit-id>/out`，记录其父目录
  - `pkg_name`: 来自 `CARGO_PKG_NAME` 环境变量（缺失时回退为 `unit_dir` 上级目录名）
  - `crate_name`: 来自 `--crate-name`
  - `target_kind`: 由 `--crate-type` / `--test` / `--crate-name` 规范化得出（如 `bin`、`lib`、`lib-test`、`build-script-build`、`proc-macro`）
  - `is_primary`: 是否存在环境变量 `CARGO_PRIMARY_PACKAGE=1`（标识 workspace/根包构建）
  - `incremental_dir`: 若存在 `-C incremental=<dir>`，记录该路径
  - `extern_paths`: 所有 `--extern <name>=<path>` 的产物路径
  - `extra_live_dirs`: 存在 `OUT_DIR` 环境变量或 `-L` 参数指向 `target/` 内 `build/<pkg>/<unit-id>/out` 目录时，记录其所属 unit 目录（保活 `build-script-run` 与 `build-script-build`）
- `last-auto-run`：仅由后台 worker 在**获取锁并完成判定/执行后**原子写入（Unix 秒级时间戳），绝不由 `targone-wrap` 预扣。
- `worker.lock`：单实例后台 worker 互斥锁。**始终以内核级 `File::try_lock()` 检测占用，绝不以文件存在性判断**；worker 崩溃或被强杀时操作系统内核会自动关闭句柄并释放锁，残留 0 字节锁文件不会阻塞后续触发。
- 规则：
  - 探测型调用（`-vV`、`--version`、`--print`、源文件参数为 `-`）直接透传，既不调额外 `rustc -vV` 也不记账。
  - `ledger.jsonl` 超过 4 MiB 时在 `apply()` 收尾阶段持 `worker.lock` 原子压缩（temp + rename），保留每个 `(profile_id, rustc_id, unit_dir)` 最新记录。
  - 坏行直接忽略；账本缺失/整体损坏时回退到无账本扫描模式。

### 4.3 Profile 发现与 `target_latest_ts` 算法（消除歧义）
- **Profile 枚举**：扫描 `target/` 深度 1（`target/<name>`）与深度 2（`target/<triple>/<name>`）。跳过固定非 profile 目录：`cargo-timings`、`tmp`、`.targone`、`doc`、`package`、`criterion` 及以 `flycheck` 开头的目录。一个目录被识别为 profile 当且仅当它直接包含以下至少一项：`.cargo-lock`、`.cargo-build-lock`、`.cargo-artifact-lock`、`build/`、`deps/`、`incremental/`、`.fingerprint/`。`profile_id` 为相对 `target/` 的 POSIX 路径（如 `debug`、`release`、`release-fast`、`wasm32-unknown-unknown/release`）。
- **布局识别**（按 profile 独立）：
  - `V2`：`build/` 下存在两级 `<pkg>/<unit-id>/` 且含 `fingerprint/` 与 `out/`，且无 `deps/` 与 `.fingerprint/`；
  - `V1`：存在 `deps/` 或 `.fingerprint/`，且无 v2 单元；
  - `Mixed`：两者并存。
- **`target_latest_ts(profile, artifact_stem)` 定义**：扫描该 profile 内属于**活跃 `rustc` 组**的所有 v2 unit，按以下归一化键建立 `HashMap<String, SystemTime>`（取最大 `invoked.timestamp` `mtime`，缺失时回退为该 unit `out/` 文件最大 `mtime`）：
  - `fingerprint/{lib,bin,cdylib,staticlib,test,example,bench}-<target_name>` 中提取的 `<target_name>.replace('-', '_')`（可准确匹配 `[lib] name = "anyeasier_lib"` 等包名与 target 名不一致的产物）；
  - 以及包目录名 `<pkg>.replace('-', '_')`。
  查询时先对 `stem(f)` 做 `replace('-', '_')`（若扩展名为 `.rlib`/`.a`/`.so`/`.dylib`，额外去除前导 `lib`）再查表；无匹配活跃 unit 时返回 `None`。

### 4.4 `gc` Pass（`clean` + `slim`）
**核心安全变更**：取消“默认 30 天未改就无条件删除活跃 `rustc` 组内 unit”的规则！长期未修改的稳定依赖或低频构建的 workspace 成员在活跃工具链下默认永久保留；仅在用户显式配置 `gc.max_idle_days = <N>` 时才按空闲天数驱逐。`gc.keep_packages` 白名单中的包永不删除。

1. **v2 单元清理（`build/<pkg>/<unit-id>/`）**：
   - 每个 profile 独立评估，互不影响（保留活跃 `debug`、`release`、交叉编译 target）。
   - **有账本模式**（按 `(profile_id, rustc_id)` 分桶，全缓存命中不触发 `rustc` 时该桶记录保持不变，不会误删）：
     - **根节点选取**：在桶内按 `unit_key = (pkg_name, target_kind, crate_name)` 分组。对 `is_primary == true` 或 `target_kind ∈ {bin, lib-test, test, bench, example}` 的 `unit_key`，仅保留最新 `ts` 的 `unit_dir` 作为根节点（若某桶内没有任何 primary/根目标记录，例如用户只跑了 `cargo build -p <dep>`，则回退为按全部 `unit_key` 各取最新 `unit_dir` 作为根，避免整桶误删）。
     - **可达闭包（解决同工具链切换 features / `RUSTFLAGS` / 依赖版本残留）**：从上述根节点出发，沿账本记录的 `extern_paths` 与 `extra_live_dirs` 所属 `unit_dir` 做 BFS 传递闭包，得到活跃集合 `live_units`；同时对 `live_units` 中任意含 `build-script-run`（`run/` 目录）的包名，保留该 `(profile_id, rustc_id, pkg_name)` 下最新 `ts` 的 `build-script-build` 单元（因 Cargo 不会将其作为 `--extern` 或 `-L` 传入主 crate）。未修改但仍被当前依赖图引用的依赖永远在 `live_units` 内（即使 6 个月未重编也不会被删）；已被新版本/新 feature/新 `RUSTFLAGS` 替代的旧 `unit_dir` 会脱离根的可达闭包。
     - **旧工具链判定**：
       - 若 `rustup toolchain list` 可用：对每个已安装工具链执行一次 `rustc +<name> -vV` 构造精确 `installed_rustc_ids` 集合；不在集合内且该桶最新 `ts` 超过 `stale_toolchain_grace_days`（或传 `--drop-old-rustc`）的桶，标记全部 unit 为 `old-rustc`。
       - 若 `rustup` 不可用（非 rustup 环境）或调用失败：回退为同 profile 内按 `rustc_id` 分组，保留最大 `ts` 的活跃 `rustc_id` 组，其余组在超过 `stale_toolchain_grace_days`（或 `--drop-old-rustc`）后标记为 `old-rustc`。
     - **被替代单元判定**：对保留的 `rustc_id` 桶，凡不在 `live_units` 内且内部最新 `mtime` 超过 `stale_toolchain_grace_days` 的 `unit_dir`，标记为 `superseded-unit`。
     - 若存在 `fingerprint/*.json` 解析失败，标记为 `Unparsed` 并跳过。
   - **无账本回退模式**：
     - 宽容读取 `fingerprint/*.json`（忽略未知字段），提取 `rustc` 整数。
     - 仅在同 profile 内按 `rustc` 整数分组：保留拥有全 profile 最大 `invoked.timestamp` `mtime` 的那个 `rustc` 组（活跃组）；其余组内单元若最新 `mtime` 超过 `stale_toolchain_grace_days`（默认 7 天，或 `--drop-old-rustc`），标记为 `old-rustc`。
     - 无法解析 `rustc` 整数的单元标记 `Unparsed` 并保守跳过。
   - **可选空闲驱逐**：仅当用户显式设置 `gc.max_idle_days = Some(d)` 时，额外清理最新 `mtime` 超过 `d` 天的非白名单 unit（标记 `idle-expired`）。
2. **遗留 v1 布局清理（`gc.clean_legacy_layout = true`）**：
   - 仅当同 profile 的布局为 `Mixed`（即已存在 v2 单元）时启用。
   - 当 v1 产物（`deps/`、`.fingerprint/`、`build/` 下直接匹配 `<pkg>-<16hex>` 的一级目录）最新 `mtime` 超过 `stale_toolchain_grace_days`（或传 `--force-legacy`），标记为 `legacy-v1`。
   - 记录所有与即将删除的 v1 文件共享 `FileId` 的 profile 顶层文件路径，供孤儿检测复核。
3. **顶层孤儿产物清理（`gc.clean_orphans = true`）**：
   - 扫描 `target/<profile>/` 顶层文件（仅限扩展名 `.exe`、`.dll`、`.lib`、`.pdb`、`.rlib`、`.d`、`.exp`、`.so`、`.dylib`）。
   - 一个顶层文件 `f` 标记为 `orphan` 当且仅当同时满足：
     1. `f` 的 `FileId` 不与该 profile 内任何**保留中**的 v2 unit `out/` 文件或保留中 v1 `deps/` 文件共享；
     2. `f.mtime` 早于 `now - stale_toolchain_grace_days`，**或** `target_latest_ts(profile, stem(f))` 返回 `Some(t)` 且 `f.mtime < t`；
     3. 不存在保留中的同名 `(pkg, 同扩展名)` 目标文件（防止误删被复制而非硬链接的最终产物）。

### 4.5 `incremental` Pass（`clean` + `slim`）
- 作用域：`target/<profile>/incremental/<crate>-<hash>/`。
- **目录级清理**（标记 `stale-incremental-dir`）：满足以下任一条件且无活跃 `s-*.lock`：
  - **有账本**：该目录不属于任何保留桶 `live_units`（§4.4 可达闭包）所记录的 `incremental_dir` 集合，且目录内文件最大 `mtime` 早于 `now - stale_toolchain_grace_days`；
  - **无账本**：同一 `<crate>` 下存在更新的 `incremental/<crate>-<other_hash>/` 目录，且当前目录内文件最大 `mtime` 早于该更新目录最大 `mtime - stale_toolchain_grace_days`；
  - **可选空闲驱逐**：用户显式设置 `gc.max_idle_days = Some(d)` 且超过 `d` 天。
- **Session 级裁剪**（标记 `stale-session`）：对保留目录，若 `s-*` 子目录数 > `incremental.keep_sessions`（默认 1）：
  - 仅在最新 `s-*` 目录同时包含非空的 `dep-graph.bin`、`query-cache.bin`、`work-products.bin` 且目录内无被占用 `s-*.lock` 时，按修改时间从旧到新删除多余的旧 `s-*` 目录及其对应 `.lock` 文件。
- 绝不删除任何成对的 `.rmeta` 文件。

### 4.6 `compress` Pass（仅 `slim`）
- 运行前探测 `FsCapabilities.supports_transparent_compression`：
  - Unix v1 返回不支持，优雅跳过并记录原因。
  - Windows 检查 NTFS + WOF 可用性；exFAT/FAT32 等不支持分区优雅跳过。
- 逐文件以读写权限打开并调用 `FSCTL_SET_EXTERNAL_BACKING`（`WOF_PROVIDER_FILE`），**绝不对目录启用 NTFS 继承压缩属性**。
- 过滤条件：
  - 按 `FileId` 去重，同一硬链接只压一次。
  - 跳过小于 `compress.min_size_bytes`（默认 64 KiB）的文件。
  - 用 `FSCTL_GET_EXTERNAL_BACKING` 检测，已压文件直接跳过（幂等）。
  - 跳过 `.lock`、`.targone/`、`fingerprint/` 及被占用的文件。
  - 对 `incremental/` 下文件要求 `mtime` 距今 >= `compress.min_age_secs`（默认 300 秒）。
- 算法常量显式命名：`xpress4k = 0`、`lzx = 1`、`xpress8k = 2`（默认）、`xpress16k = 3`（在 `sample.rlib` 实测比 `xpress8k` 更快且更小，用户可在配置或 `--algorithm` 选用）。
- 并发度：`compress.threads = 0` 时取 `clamp(cpu_count / 2, 1, 4)`。
- `err=344`（不可压缩）、共享冲突、权限不足等统一映射为 `Skipped { reason }`，不中断其他文件。

### 4.7 `dedup` Pass（仅 `slim`，**默认关闭**）
因实测同 `target/` 未硬链接重复仅 200.76 MB（< 1%），且硬链接共享可变 inode（若未来 `build.rs` 使用 `fs::copy` 原地覆盖写入会波及兄弟路径并改变双方 `mtime`），v1 保留完整实现但**默认 `dedup.enabled = false`**，须在配置显式开启或传入 `--with-dedup`。

启用时强制执行以下 fail-closed 规则：
- 不支持硬链接时跳过；按 `FileId` 去重。
- **严格白名单**：仅扫描 `build/<pkg>/<unit-id>/out/`（v2）或 `build/<pkg>-<hash>/out/`（v1）下、大小 >= `min_size_bytes`（默认 256 KiB）的文件，并排除 `.rlib`、`.rmeta`、`.exe`、`.dll`、`.pdb`、`.o`、`.bin`、`.d`、`.exp`、`.so`、`.dylib`、`.a`、`.lock`。
- **完整 `.d` 索引（fail-closed）**：扫描整个 `target/` 内所有 `.d` 文件建立被引用路径集合；任意 `.d` 文件读取失败即中止本次 `dedup` 并记入 `skipped`。命中引用集合的路径一律排除。
- **精确 `mtime` 相等**：`strict_mtime = true`（默认）时，仅在同一 `size → 64 KiB 头尾 BLAKE3 → 全量 BLAKE3` 组内且 **`mtime` 完全相等** 的文件间创建硬链接（设为 `false` 时放宽 `mtime` 相等校验，但仍保留白名单与 `.d` 排除）。
- 同目录创建临时硬链接后原子替换，失败立即清理临时文件。
- `PassReport` 中显式附带共享可变 inode 注意事项提示。

---

## 5. 配置规范

### 5.1 加载、发现与相对路径规则
优先级从低到高：
1. 内置默认值
2. 全局配置：Windows `%APPDATA%\targone\config.toml`；Unix `$XDG_CONFIG_HOME/targone/config.toml` 或 `$HOME/.config/targone/config.toml`
3. 项目级配置：
   - 若指定 `--config <path>`，直接使用该文件（不存在则报错退出 1）；
   - 否则从 `cwd` 向上查找最近的 Cargo workspace 根（含 `[workspace]` 的 `Cargo.toml`，若无则取最顶层 `Cargo.toml`），在向上沿途查找首个 `targone.toml`（这样即使 `CARGO_TARGET_DIR` 指到项目外，或在 workspace 子目录运行，都能正确命中项目配置）；
   - 仅当 `cwd` 不在任何 Cargo 项目内时，回退到从 `--target-dir` 父目录向上查找。
4. CLI 命令行参数

配置文件内的任何相对路径一律相对**该配置文件所在目录**解析。

未传 `--target-dir` 时按顺序解析：`CARGO_TARGET_DIR`（若为相对路径，**相对 `cwd` 解析**，已用 Cargo `1.101.0` 在 `ws/crate_a` 子目录实测确认）→ `<workspace_root>/target`。

### 5.2 默认 TOML 结构
```toml
[general]
default_mode = "clean"          # "clean" | "slim"

[gc]
enabled = true
stale_toolchain_grace_days = 7  # 旧 rustc 组 / 遗留 v1 / 孤儿宽限期
clean_legacy_layout = true      # 仅在 Mixed（v2 已存在）时生效
clean_orphans = true            # 清理顶层孤儿产物
# max_idle_days = 90            # 默认不设：活跃 rustc 组内长期未改的 crate 默认永久保留
keep_packages = []              # 永不删除的包名白名单

[incremental]
enabled = true
keep_sessions = 1               # 每个目录保留最新完整 s-* session 数量

[compress]
enabled = true                  # 仅在 slim 挡生效
algorithm = "xpress8k"          # "xpress4k" | "xpress8k" | "xpress16k" | "lzx"
min_size_bytes = 65536          # 64 KiB
min_age_secs = 300              # 跳过最近 5 分钟内修改的增量文件
threads = 0                     # 0 = clamp(cpu_count / 2, 1, 4)

[dedup]
enabled = false                 # 仅在 slim 挡生效；默认关闭（收益 <1% 且共享可变 inode）
min_size_bytes = 262144         # 256 KiB
strict_mtime = true

[auto]
enabled = false                 # 是否由 targone-wrap 后台自动触发
mode = "clean"                  # "clean" | "slim"
max_size_gb = 8.0               # 唯一占用超过阈值时触发
min_interval_secs = 3600        # 冷却间隔（仅在 worker 拿锁执行完毕后写入）
lock_wait_secs = 300            # 后台等待 Cargo 释放锁的最长秒数
```

---

## 6. CLI 与 `targone-wrap` 接口

### 6.1 子命令（`targone`，若 `argv[1] == "targone"` 自动剥离以兼容 `cargo targone`）
通用参数：`[--target-dir <path>] [--config <path>] [--json]`
- `targone status`：纯只读。输出布局（`v1`/`v2`/`mixed`）、逻辑大小、唯一大小（按 `FileId`）、实际磁盘占用（`GetCompressedFileSizeW`）、FS 能力、各 profile 构成、分类可回收/可压缩估算。
- `targone clean [--dry-run] [--verbose] [--yes] [--quiet] [--force-legacy] [--drop-old-rustc] [--max-size-check <gb>]`
- `targone slim [--dry-run] [--verbose] [--yes] [--quiet] [--algorithm <alg>] [--with-dedup] [--force-legacy] [--drop-old-rustc] [--max-size-check <gb>]`
  - TTY 且未传 `--yes` / `--quiet` / `--dry-run` 时，先展示按类别统计的拟删/拟压汇总并询问 `[y/N]` 确认。
  - `--verbose` 打印完整逐条路径清单。
  - `--max-size-check <gb>`：仅当当前唯一占用 >= `<gb>` 时才执行实际操作。
- `targone init [--global] [--with-wrapper]`：生成默认 `targone.toml`（已存在时拒绝覆盖）；`--with-wrapper` 打印 `.cargo/config.toml` 配置片段（`[build]\nrustc-wrapper = "targone-wrap"`）。
- `targone wrap <rustc> [args...]`：与 `targone-wrap` 同逻辑的显式子命令入口。

### 6.2 `targone-wrap` 与后台分离进程协议
Cargo 的 `[build] rustc-wrapper` 只接收单个可执行文件路径，因此提供独立轻量二进制 `targone-wrap`：
1. 原样 spawn `<rustc>` 及全部后续参数，继承 stdin/stdout/stderr。
2. 探测型调用直接返回 `<rustc>` 退出码，不额外调用 `rustc -vV`、不记账、不触发后台。
3. 仅当 `<rustc>` 退出码为 `0` 时，获取真实工具链身份 `rustc_id`（非 proxy 路径走 §4.2 `rustc-cache.json`，proxy 路径直接调用 `<rustc> -vV`），并向 `target/.targone/ledger.jsonl` 追加单条记录。
4. 若 `auto.enabled = true`：
   - **只读检查** `last-auto-run`：若已超过 `auto.min_interval_secs`，且 `worker.lock` 不存在或 `File::try_lock()` 成功（内核级锁，进程崩溃后自动释放，不以文件存在性判断），则拉起分离后台进程 `targone <auto.mode> --target-dir <target> --max-size-check <gb> --quiet`（**`targone-wrap` 不写 `last-auto-run`**）。
   - **Windows 分离拉起**：优先定位 `targone-wrap.exe` 同目录的 `targone.exe`（回退 `PATH`）；设置 `creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)`，**强制将 `stdin`/`stdout`/`stderr` 全部重定向为 `Stdio::null()`**，绝不继承 Cargo 管道导致构建挂起。
   - **Unix 分离拉起**：三路 stdio 重定向为 `Stdio::null()`。
5. **后台 worker 执行流程**：
   1. 对 `target/.targone/worker.lock` 执行非阻塞 `try_lock()`，失败立即退出 `0`（单实例保证）。
   2. 再次校验 `last-auto-run`（防止并发竞态）。
   3. 以 250 ms 间隔轮询 `try_lock()` 目标 profile 的全部三个 Cargo 锁，最长等待 `auto.lock_wait_secs`（默认 300 秒）。**超时仍被占用则直接退出 `0`，不写 `last-auto-run`**。
   4. 成功持锁后检查唯一占用是否 >= `max_size_gb`：超阈值则执行 `clean` / `slim`，未超阈值则 no-op。
   5. 仅在第 4 步正常完成后，原子写入 `last-auto-run`。出错时不重试，等待下次构建再触发。
6. 故障隔离：`targone-wrap` 内记账或拉起后台的任何错误均被吞掉（仅 `TARGONE_DEBUG=1` 时写诊断到 stderr），始终完整保留 `<rustc>` 输出与退出码。

### 6.3 退出码与 JSON 输出
- `0`：正常完成（含部分文件被跳过或后台条件未满足安静退出）。
- `1`：配置错误、参数非法或目标 `target/` 目录不存在。
- `--json` 输出包含 `schema_version: 1`、`mode`、`dry_run`、`layout`、`capabilities`、`before`、`after`、`reclaimed_bytes`、`elapsed_ms`、`passes[]`（每项含 `name`、`categories[]`、`actions_count`、`skipped[]`、`warnings[]`）。

---

## 7. 错误处理原则
- 单文件 I/O 失败一律记入 `PassReport.skipped` 并继续。
- 所有写/删前校验目标规范化路径位于 `target_dir` 内。
- 账本损坏跳过坏行或回退无账本模式；`fingerprint/*.json` 结构异常标记 `Unparsed` 并跳过。
- `targone-wrap` 对编译流程保持完全故障隔离。

---

## 8. 测试与验证方案

1. **单元测试（`tempfile` 合成目录）**
   - `config`：默认项、全局/项目/CLI 合并、外部 `CARGO_TARGET_DIR` 与 workspace 子目录发现、`--config` 覆盖、相对路径锚定。
   - `scanner`：深度 1/2 profile 枚举与忽略规则、v2/v1/mixed 布局识别、宽容 JSON 解析与 `Unparsed` 保守跳过。
   - `ledger`：追加写入、坏行跳过、`--extern` 与 `extra_live_dirs` 保活、原子压缩、探测调用忽略。
   - `gc`：有账本（含全缓存命中场景）不误删、无账本活跃 `rustc` 组永久保留、旧 `rustc` 组宽限期、白名单 `keep_packages`、v1 遗留清理、顶层孤儿判定。
   - `incremental`：三态 session 完整性校验、`s-*.lock` 占用跳过、多余旧 session 删除。
   - `dedup`：默认关闭、白名单过滤、fail-closed `.d` 扫描、`mtime` 全等校验、原子替换失败回滚。
   - 路径安全边界：拒绝越界路径与目录外符号链接。
2. **并发锁集成测试**
   - 人工持锁 `.cargo-build-lock` / `.cargo-artifact-lock` / `.cargo-lock` 任一文件时，断言 `targone clean` 跳过该 profile 且零改动。
   - 验证 `--dry-run` 不创建任何锁文件或 `.targone/` 目录。
3. **Windows NTFS WOF 集成测试（`#[cfg(windows)]`）**
   - 在 NTFS 临时文件上测试 `xpress8k`、`xpress16k`、`lzx` 压缩，断言字节一致、`mtime`/`FileId`/`links` 保留、幂等跳过、`err=344` 随机数据跳过、`GetCompressedFileSizeW` 准确性与 `FSCTL_GET_EXTERNAL_BACKING` 探测准确性。
4. **端到端 Cargo 缓存与开销测试**
   - 构造最小测试 Cargo workspace（含库依赖 + 二进制目标）：
     - `cargo build` → `targone clean --yes` → `cargo build`：断言二次构建 0 个 crate 重编；
     - `cargo build` → `targone slim --yes` → `cargo build`：断言二次构建 0 个 crate 重编且产物输出一致；
     - 启用 `targone-wrap` 执行 `cargo build`：断言 `ledger.jsonl` 记录真实 `rustc_id`、`unit_dir`、`extern_paths`，并验证 rustup 切换工具链场景下不串号；测量冷编译开销 <= 5%；
     - 验证 `targone-wrap` 后台分离拉起不挂起 Cargo stdout/stderr 管道，且在锁被占用时不提前扣 `last-auto-run`；
     - `targone slim --yes` 后修改根 crate 一行源码，验证增量编译正常且结果正确。
5. **真实项目基准验证**
   - 在 `D:\project\Rust\AnyEasier\target` 上只读运行 `targone status` 与 `clean --dry-run` / `slim --dry-run`，校验耗时 <= 3 秒并展示分类清单。
   - 经用户确认后实际执行 `clean` 与 `slim`，记录前后唯一大小、真实磁盘占用与耗时，并离线运行 `cargo build` 校验 0 重编。

---

## 9. 未来扩展点（v1 之外）
- 实现 `SharedCasStore`：同一磁盘卷内跨多个 Rust 项目共享内容寻址硬链接。
- 为 `unix.rs` 增加 Linux btrfs/zfs 与 macOS APFS 透明压缩/克隆后端。
- 提供按 profile 总体积上限的 LRU 驱逐策略。
