# Scarlet unikernel mode 検討レポート

> 過去の記録。現在の実行モデルと検証結果は [UNIKERNEL_STD.md](UNIKERNEL_STD.md) 第11章を参照。

対象: この worktree（`origin/dev`、コミット `fc069b5`）をコード読解した結果。ビルド・実行による計測は行っていない。
表記: **事実** はコードから確認した内容、**推測** はコードからの解釈、**提案** は今後の設計案。パスはリポジトリルートからの相対パス。

## 1. 現状構造

### 1.1 kernel crate の構成と feature

**事実**

- カーネルは単一の `no_std` ライブラリ crate `scarlet` で、実行ファイルとブートエントリはプロジェクト側の BSP が持つ（`kernel/Cargo.toml:1-24`、`docs/kernel/README.md:7-26`）。BSP は生成された `scarlet-modules` crate を経由してカーネルと有効な静的モジュールをリンクし、`scarlet_modules::force_link()` を呼ぶ（`projects/aarch64-limine-microvm/bsp/src/main.rs:15-20`、`projects/aarch64-limine-full/bsp/src/main.rs:18-20`）。
- `kernel/src/lib.rs:286-323` で公開される主要モジュールは `abi`, `arch`, `boot`, `device`, `drivers`, `earlycon`, `earlyfb`, `environment`, `executor`, `fs`, `initcall`, `interrupt`, `ipc`, `library`, `lsm`, `mem`, `object`, `profiler`, `random`, `sched`, `shield`, `sync`, `syscall`, `system`, `system_power`, `task`, `time`, `timer`, `traits`, `vm` など。`kernel/src` 配下は 620 個の `.rs`、約 36.5 万行。
- 定義された feature は粗い区分のみ（`kernel/Cargo.toml:26-39`）:
  - `default = ["network", "user-fpu", "user-vector", "hypervisor", "limine"]`
  - 追加 feature: `profiler`, `sync-debug`, `network`, `wireless-mock`, `user-fpu`, `user-vector`, `hypervisor`, `limine`, `linux-boot`, `hosted`
- `lib.rs:297-309` で `cfg(feature=...)` が付くのは主に `hosted`, `hypervisor`, `network` のモジュール宣言だけである。ABI（`abi/mod.rs:25-28`）、デバイス種別（`device/mod.rs:9-44`）、ドライバ（`drivers/mod.rs`）、FS と FS ドライバ（`fs/vfs_v2/mod.rs:35-52`、`fs/vfs_v2/drivers/mod.rs:32-39`）、shield（`lib.rs:314`）、sched/task、syscall などには個別 feature がない。個々のドライバ、FS ドライバ、ABI 実装をビルドから外す仕組みは現状ない。
- `hosted` は `hosted` と `limine`/`linux-boot`/`hypervisor` の同時指定を `compile_error!` で禁止する（`lib.rs:332-336`）。

### 1.2 boot から initcall までの初期化経路

**事実**

- AArch64 の Bare-metal 入口は BSP の `arch_start_kernel` → `limine_entry()` で、Limine の応答と FDT から `BootInfo` を作り、スタックを切り替えて `start_kernel(&BootInfo)` を呼ぶ（`projects/aarch64-limine-microvm/bsp/src/main.rs:17-21`、`kernel/src/arch/aarch64/boot/limine.rs:553-715`）。
- `start_kernel()`（`kernel/src/lib.rs:704-748`）の順序:
  1. earlyfb、CPU feature 報告、boot CPU 登録
  2. `prepare_bare_metal_memory()`（`lib.rs:751-870`）: PMM 初期化、**固定 512 MiB のカーネルヒープを物理連続領域として確保**（`lib.rs:811-817`、定数は `environment/layout64.rs:21-22`）、boot ページテーブル切替、FDT とヒープ初期化
  3. `early_initcall_call()` → `driver_initcall_call()`
  4. `kernel_vm_init()`（カーネル VM 初期化）
  5. `lsm::symbol::init_kernel_symbols()`
  6. `start_prepared_kernel(PreparedBoot { ... })`
- `start_prepared_kernel()`（`kernel/src/lib.rs:892-1137`）の順序:
  1. `new_user_task("init")` を作成・登録
  2. `DeviceManager::populate_devices_from_source()`（Critical）→ 割り込みコントローラ初期化
  3. `#[cfg(feature = "network")] NetworkManager::init()` → 残りのデバイス探索 → PCI probe → Graphics
  4. `call_initcalls()`（late initcall 群）
  5. CPU 割り込み有効化 → カーネルタイマー初期化 → wall clock seed
  6. `init_global_vfs_manager()` → initramfs マウント → deferred probe 再試行 → cmdline のネットワーク設定 → hypervisor 初期化
  7. init タスクへの VFS・network root 設定（`lib.rs:1058-1069`）→ `TransparentExecutor::execute_binary("/init", ...)`（ELF ロード、`lib.rs:1087-1114`）
  8. `start_scheduler()` → AP 起動 → `enter_first_task()`（`lib.rs:1121-1136`）
- initcall の実体は、マクロが `#[used]` の関数ポインタを `.initcall.early` / `.initcall.driver` / `.initcall.late`（host 上では `sc_init_*` セクション）に置き、リンカスクリプトの境界シンボル間を走査して呼ぶ方式（`kernel/src/initcall/early.rs:5-48`、`driver.rs:29-72`、`late.rs:1-16`、`initcall/mod.rs:30-60`、`kernel/lds/aarch64_limine.ld` の `.initcall` セクション）。`call_initcalls()` は名前と違い `__INITCALL_DRIVER_END` から `__INITCALL_END`（late）までを実行する（`initcall/mod.rs:42-60`）。
- `early_initcall!` / `driver_initcall!` / `late_initcall!` の登録は `kernel/src` に 58 箇所あり、ABI 登録（Scarlet/Linux/xv6/Android）、割り込みコントローラ、UART、VirtIO/PCI/USB、TTY、CPU freq、ファイルシステムドライバ（tmpfs, cpiofs, devfs, devpts, ext2, fat32, overlayfs）、乱数、タスク reaper などを含む。モジュール単位の feature ゲートはない。
- hosted では `hosted/mod.rs:232-266` の `prepare()` が early/driver initcall を呼び、`hosted/mod.rs:169-188` の `Platform::boot()` が同じ `start_prepared_kernel()` に入る。late initcall は `initcall/hosted.rs:31-69` がホスト用セクションを走査する。

**何が全体を到達可能にしているか（事実と解釈）**

- **事実**: `start_kernel`/`start_prepared_kernel` が `DeviceManager`, `GraphicsManager`, `NetworkManager`, `init_global_vfs_manager`, `TransparentExecutor`, `scheduler`, `hypervisor` などを直接名指しで呼ぶ。さらに、コンパイルされた全モジュール内の `#[used]` initcall がリンカセクション経由で実行される。単一 crate なので Rust のモジュール可視性は緩く、どのモジュールも `crate::...` で他サブシステムへ直接依存できる（依存 DAG を強制する境界がない）。
- **事実**: 多くのサブシステムがプロセス全体のグローバルシングルトンを持つ。例: `DeviceManager` の `static MANAGER`（`device/manager.rs:210,308-310`）、`NetworkManager` の `static GLOBAL_NETWORK_MANAGER`（`network/mod.rs:399-401,1407-1412`）、`GLOBAL_VFS_MANAGER`（`fs/vfs_v2/manager.rs:224,2350-2368`）、`FS_DRIVER_MANAGER`（`fs/mod.rs:771,787-789`）、`AbiRegistry`（`abi/mod.rs` の `AbiRegistry::global`）、スケジューラの `TASK_POOL` と per-CPU 配列（`sched/scheduler.rs:71-79,1031-1059`）、割り込みマネージャ（`interrupt`）など。
- **解釈**: 現在の「全体が到達可能」な状態は (a) 単一 crate の無制限の直接参照、(b) `start_prepared_kernel` の直列ハードコード、(c) リンカセクションの initcall 一括収集、(d) BSP の `force_link()`、(e) グローバルシングルトンの組み合わせで成立している。Unikraft 型の「必要なライブラリだけを選んでリンクする」構成とは逆に、feature を切らない限り全サブシステムがコンパイル対象になりやすい。

### 1.3 task / process / アドレス空間 / syscall の前提

**事実**

- `Task` は単一の巨大構造体で、ID/名前/namespace/親子関係、CPU 会計・scheduler 状態、VMM・ページ確保、VFS と MountNamespace、network domain、Execution Environment、process scope/resource group、Shield の subject/credentials/execution restrictions、ABI モジュール、handle table、event queue、software timers、deadline、固定優先度状態などを同時に持つ（`kernel/src/task/mod.rs:788-1030`、特に `932-971` と `1150-1269`）。生成時に既定 ABI として `ScarletAbi` を必ず持つ（`task/mod.rs:1255`）。
- `Task::init()` は User タスクなら `user_vm_init()` で新しい ASID のアドレス空間とユーザスタック・トランポリンを作る（`task/mod.rs:1272-1296`、`vm/mod.rs:403-416`）。User タスクのアドレス空間にはカーネル領域もマップされる（`vm/mod.rs:418-455`）。カーネルタスクも専用 VMM を持つ（`task/mod.rs:1156-1158`）。
- スケジューラはグローバル `TaskPool`、per-CPU キュー、現在タスクの per-CPU ポインタで動く（`sched/scheduler.rs:71-79,1031-1059`）。`mytask()` は実行 CPU から現在タスクを引く（`task/mod.rs:4338-4351`）。
- システムコール経路: ユーザ EL0 の SVC/ecall → トラップハンドラ → `abi::syscall_dispatcher()`（AArch64 は `arch/aarch64/trap/exception.rs:226-238`）。`syscall_dispatcher()` は `mytask().unwrap()` し、syscall 記録、Shield の `execution_restrictions` 判定、native call なら `syscall_handler_number()`、それ以外は現在タスクの ABI モジュールの `handle_syscall()` を呼ぶ（`abi/mod.rs:681-737`）。ABI 実装は `late_initcall!` で登録される（`abi/scarlet/aarch64.rs:1061-1065`、`abi/linux/aarch64/mod.rs:461-465`）。
- 各 syscall ハンドラは `&mut Trapframe` を受け取り、引数を trapframe から読み、`trapframe.increment_pc_next(&task)` し、`mytask()` で現在タスクを取得し、ユーザポインタは `copy_from_user`/`copy_to_user` で現在タスクのページテーブルを使ってアクセスする。ブロックや待機は scheduler/waker と event 配信に依存する（例: `ipc/syscall.rs:636-739`、`executor/syscall.rs:184-288`）。Scarlet native の syscall 番号表は `syscall/mod.rs:222-500` に全サブシステム分が一枚の `syscall_table!` として並ぶ。Linux/xv6 は別テーブルを持つ（`abi/linux/generic/mod.rs`、`abi/xv6/riscv64/mod.rs`）。

**解釈**: 現在の実行モデルは「EL0 ユーザタスク + per-task ページテーブル + Trapframe + ABI 選択 + scheduler + グローバルタスク探索」が前提であり、単一アドレス空間・単一アプリを直接関数呼び出しする unikernel とは前提が逆向きである。

## 2. Scarlet における unikernel mode の定義案

### 2.1 既存の microvm と hosted の位置づけ

**事実**

- **microvm はカーネルモードではなく、プロジェクト/ディストリ構成の一つ**。`projects/aarch64-limine-microvm/scarlet.toml` はカーネル feature に `network, user-fpu, user-vector, hypervisor, limine` を指定する。`images.nix:4-27` は `microvm-init` を `/init` に置いた initramfs と rootfs を作り、`user/bin/src/microvm_init.rs:6-76` はユーザ空間から rootfs をマウントし Linux Environment を作って Firecracker を exec する。カーネル側に microvm 専用の feature や分岐はない。
- **hosted はカーネルをホストプロセス上で動かすプラットフォームモード**。`hosted` feature で `kernel` は AArch64 Linux/macOS/iOS 向けにコンパイルされ、`std` を使い（`lib.rs:329-330`）、自前の boot/実行基盤を選ぶため `limine` 等と排他（`lib.rs:332-336`）。`start_kernel` は `#[cfg(not(feature = "hosted"))]` で外れ（`lib.rs:704`）、`hosted::prepare()`/`Platform::boot()` から共通の `start_prepared_kernel()` に入る（`hosted/mod.rs:169-188,232-266`）。ゲスト実行は worker process、macOS の Hypervisor.framework、iOS の in-process バックエンドを使い（`hosted/mod.rs:29-91`）、マルチタスク、syscall、VFS、ABI、ELF ローダはそのまま残る。

**指摘**: どちらも「単一アプリ・単一アドレス空間・直接呼び出しのライブラリ OS」ではない。microvm は既存フルカーネルのユースケース、hosted は実行ホストの違いであり、unikernel mode の代用品にはならない。

### 2.2 定義案

**提案**

Scarlet の unikernel mode を次の性質で定義するのが妥当である。

1. **単一アプリ・単一イメージ**: アプリケーションが、選択したカーネル機能ライブラリと静的リンクされ、1 つの実行イメージになる。外部の `/init` ELF、initramfs、rootfs を起動の必須条件としない。
2. **単一アドレス空間・単一保護ドメイン**: ベースラインではタスクごとのページテーブル/ASID を作らず、ブート CPU の 1 アドレス空間でアプリを実行する。アプリはカーネルと同じ特権（EL1）で動き、カーネルサービスを Rust の通常関数呼び出しとして使う。syscall トラップを必須の呼び出し境界にしない。
3. **ライブラリとしての OS 機能**: メモリ管理、同期、タイマー、割り込み、デバイスドライバ、必要ならネットワークやファイルアクセスを、アプリが選んだ分だけリンクする。スケジューラ、プロセス、VFS、socket、Shield はベースライン必須ではなく、必要時に追加するライブラリ/feature とする。
4. **起動処理の最小化**: boot はプラットフォーム初期化（CPU、ページテーブル、メモリ、FDT、コンソール、必要なデバイス）だけを行い、直接アプリのエントリへ遷移する。`/init` の ELF ロード、VFS マウント、デバイス全探索、全 initcall 実行を必須にしない。
5. **並行性モデルは選択制**: ベースラインは単一スレッド（割り込み併用可）。マルチタスク/非同期実行が必要なら、後から協調/プリエンプティブ実行基盤を追加する。

**補足（推測・境界）**:

- 既存の「単一 ELF を唯一の `/init` として動かすだけ」の構成は、アドレス空間分離、syscall 境界、VFS/ELF ローダ、scheduler を残すため、ここでの unikernel mode とは呼ばず「単一アプリ向けプロファイル」と区別するのが良い。
- EL0 を残しつつ単一アドレス空間にする案は保護境界として意味が薄く、Scarlet の trampoline/ABI/syscall 前提も残るため、まずは EL1 実行のライブラリ OS（Unikraft など既存の単一アドレス空間ライブラリ OS と同じ系統）を第一候補とし、EL0 互換アプリ実行は別の互換層と位置づけるのが現実的。
- アプリの書き方（`no_std` Rust で kernel crate の API を直接使うのか、`scarlet_std` 相当の新しい unikernel ランタイムを用意するのか）は未決。既存の `user/std` は syscall ベースなので、そのままでは直接関数呼び出しでは動かないと推測される。

## 3. 結合のブロッカー

### 3.1 network

**事実: 「network を外すとビルドできない」は現在も成立している。**

`network` feature が制御しているのは主に `pub mod network` の宣言と数箇所の `#[cfg]` だけで、feature を切ると存在しない `crate::network` を無条件に参照する箇所が多数残る。代表例:

- `kernel/src/lib.rs:308-309` は `#[cfg(feature = "network")] pub mod network;` だが、`lib.rs:1069` は無条件に `task.set_network(crate::network::NetworkManager::root().clone())` を呼ぶ。
- `kernel/src/task/mod.rs:939` の `network: IrqRwSpinLock<Option<Arc<crate::network::NetworkManager>>>` と `3892-3900` の `network()`/`set_network()` は無条件。`new_exec_image()` もコピーする。
- `kernel/src/executor/environment.rs:15,74-93` は `EnvironmentState` に `Option<Arc<crate::network::NetworkManager>>` を無条件に持つ。`executor/syscall.rs:184-215,268-283` は `NetworkManager::new_domain()` / `veth::create_pair` / `network::syscall::configure_ipv4_request` を無条件に参照し、`syscall/mod.rs:288-290` の syscall テーブルにも登録されている。
- `kernel/src/syscall/mod.rs:99-108` は `use crate::network::syscall::{...}` を無条件にインポートし、`463-490` の socket/network syscall エントリも無条件。
- `kernel/src/ipc/syscall.rs:658,714,782,794` はソケット経由の handle 送受信で `crate::network::local::LocalSocket` / `MAX_HANDLE_DATA_RECORD_SIZE` を無条件に参照する。つまりローカルソケットが IPC の一部になっている。
- `kernel/src/fs/vfs_v2/drivers/tmpfs/mod.rs:24,1239-1302` は `crate::network::NetworkManager` と `SocketObject` を無条件に使い、ソケットファイル生成時に `NetworkManager::get_manager().get_socket(info.socket_id)` を引く。`fs/mod.rs:320-333` の `SocketFileInfo`/`FileType::Socket` も無条件。
- `kernel/src/drivers/network/mod.rs:1` は `virtio_net` を無条件に公開し、`drivers/network/virtio_net.rs:40-43` が `crate::network::*` を無条件に参照する。`drivers/mod.rs` は `network`/`usb` を無条件に公開しており、`drivers/usb/cdc_ncm.rs:10,23-25` と `drivers/usb/xhci/mod.rs:59` も `crate::network::profile` や `NetworkManager` を無条件に参照する。`device/mod.rs:43-44` の `wireless` だけが `#[cfg(feature = "network")]`。
- ABI では `abi/mod.rs:25-28` が全 ABI を無条件公開し、`abi/linux/generic/mod.rs:33` が `socket` を公開、`abi/linux/generic/socket.rs:1-17` が `crate::network::*` を無条件に import する（`#[path = "local_datagram.rs"] mod datagram;` も同様）。`abi/linux/generic/proc.rs:141,1410`、`proc_fd.rs:408-415`、`quota.rs:56-69` などにも無条件利用がある（`proc_text.rs` など一部は `cfg(feature = "network")` で分岐している）。
- `shield/authorization.rs:91-102` など一部は feature でゲートされているが、ネットワーク側から Shield を呼ぶ構造自体は残る。

**network を切った場合に壊れる範囲（コード読解に基づく推測）**

仮に上記へ `cfg` を付けてコンパイルを通しても、単に TCP/IP が消えるだけでは済まない。

- ローカルソケット（`network::local`）が `ipc/syscall.rs`、`VfsManager`/tmpfs、Linux ABI の `AF_UNIX`、handle 転送に使われているため、通信のないアプリでも IPC や socketpair が失われる。まず「ソケット抽象/ローカル IPC」と「IP プロトコルスタック」を分離する必要がある。
- タスクの network domain（`Task.network`、`Environment.network`）は `new_domain`、veth、clone/unshare(CLONE_NEWNET)、exec、proc 表示など広範囲に前提化されている。
- `Exec`/`Environment`/VFS の socket ファイルと Linux ABI の socket/proc/quota 表示、USB CDC-NCM・virtio-net ドライバ、ネットワーク設定 syscall は、feature を切った状態では stub（`ENOSYS`/`EOPNOTSUPP` 等）か削除が必要になる。
- したがって、「network off でビルドが通る」状態にするには、少なくとも `Task`/`Environment`/`executor`/`ipc`/`tmpfs`/ドライバ/ABI/syscall 表の整理が必要で、単純な feature 追加では終わらない。

### 3.2 shield

**事実**

- Shield には feature ゲートがない（`lib.rs:314` で無条件公開）。`Task` は `socket_creation_label`, `creation_label`, `security_subject`, `pending_exec_transition`, `credentials`, `execution_restrictions` を無条件に持つ（`task/mod.rs:952-961`、初期値も `1230-1240`）。
- `AbiModule` trait と syscall 経路が Shield 型を直接使う。`AbiModule::handle_execution_denial` は `crate::shield::execution::Denial` を受け取り（`abi/mod.rs` の trait 定義）、`syscall_dispatcher` は毎回 `execution_denial()` を評価する（`abi/mod.rs:702-737`）。
- syscall 表に Shield 専用 syscall が並ぶ（`syscall/mod.rs:255-279`）。
- VFS のコア trait が Shield 型に依存する。`VfsNode` は `shield_labels()`, `read_label_metadata()`, `write_label_metadata()`, `inode_security()` を持ち（`fs/vfs_v2/core.rs:8,209-301`）、`FileSystemOperations::create_labeled` は `shield::file::CreateContext` を受ける（`core.rs:439-455`）。`fs/mod.rs:337-345` の `FilePermission::Inode` も `shield::access::InodeAccess` を埋め込む。VFS manager は open/rename 時に `access::check` / `FileGrant` を呼ぶ（`fs/vfs_v2/manager.rs:2303-2325` など、`fs/vfs_v2/drivers/tmpfs/mod.rs`、`ext2`、`overlayfs`、`fat32` にも Shield 型が多数出る）。
- `shield/access.rs` 自体が `fs::vfs_v2::core::VfsNode` と `task::mytask` を import する（`shield/access.rs:3-8`）。crate 分割する場合は `shield` と `fs` と `task` の間で循環が生じる。
- `kernel/src/shield/` の外からの参照は 369 箇所あり、Linux/Android ABI、Scarlet ABI、syscall、executor、fs、object にも及ぶ（例: `abi/android/security.rs`、`abi/linux/generic/*`）。

**差し替え可能性の評価（解釈・提案）**

- ランタイム上は、`security_subject` が `None` なら `Target::grant()` は要求権限をそのまま返し（`shield/authorization.rs:20-23`）、初期化時の `Credentials::bootstrap()` は `ALL_AUTHORITY` を持つ（`shield/identity.rs:86-96`）。そのため「単一の完全信頼アプリを、ポリシーなし・bootstrap 権限で動かす」ことは、Shield を残したままでも比較的容易に実現できる。
- 一方で「Shield を外す/別エンジンに差し替える」ことは現状の直接呼び出し・具体型依存・Task/FS/ABI への埋め込みのため、単純な差し替えではない。`Policy` は具体構造体で、強制点は free function と trait メソッドに直接埋め込まれており、ポリシーエンジンの trait 境界がない。
- 提案: unikernel では第一段階として「Shield をプラグイン可能にする」より先に、`shield` feature と **no-policy バックエンド**（`security_subject=None`、ラベル操作はデフォルト実装、syscall は `ENOSYS`、VFS の ACL フィールドは feature で省略）を用意する。os の信頼モデル上、単一信頼アプリに MAC ラベルを強制する価値は薄いので、まずそちらを外せることを優先するのが費用対効果が高い。将来マルチタスクやマルチテナントを足す場合にポリシーエンジンを差し替えるなら、その時に `shield-api` trait を切る。

### 3.3 fs / VFS

**事実**

- VFS コアは Shield（前述）、`object` の capability trait（`FileObject`, `StreamOps`, `Selectable`, `MappingOps` など、`fs/vfs_v2/core.rs:23-30`）、`device`（`DeviceFileInfo`, DevFS、`block`）、`vm`（`MemoryArea`, ページキャッシュ）、タスク（`VfsManager` を Task が持つ、`task/mod.rs:932-934`）に依存する。
- `VfsManager::new()` はコア内部で直接 `TmpFS::new(0)` を root に作る（`fs/vfs_v2/manager.rs:226-232`）。FS コアが特定の FS ドライバに依存している。
- FS ドライバは `fs/vfs_v2/drivers/mod.rs:32-39` で全て無条件公開され、`driver_initcall!` で登録される。ファイルシステムドライバマネージャはグローバルシングルトン（`fs/mod.rs:771,787-789`）。
- 起動経路が VFS と initramfs を必須にしている。`start_prepared_kernel` は `init_global_vfs_manager()`、`init_initramfs()`、`TransparentExecutor::execute_binary(init_path, ...)` を呼ぶ（`lib.rs:1013-1025,1087-1114`）。`KernelObject` は `File`/`Pipe` 等の variant を中央 enum に持つ（`object/mod.rs:32-58`）。
- tmpfs はソケットファイルのために network に依存している（3.1）。`FileType::Socket` は FS の共通型（`fs/mod.rs:320-333`）。

**解釈**: unikernel のベースラインで FS を外すには、`start_prepared_kernel` を通ること自体をやめ、直接アプリ入口へ移るのが最小変更になる。VFS を残したい場合も、`VfsManager::new()` の tmpfs 固定、Shield ラベル、socket ファイル、`KernelObject::File`、ELF ローダとの結合を切る必要がある。ファイルアクセスが必要な unikernel では、後から「埋め込み読み取り専用 FS」や「アプリ提供の単純なファイル trait」を追加する方が、フル VFS を引きずるより小さいと推測する。

### 3.4 デバイス・ドライバ

**事実**

- `device/mod.rs:9-44` は audio/block/bluetooth/char/clk/cpufreq/devfreq/dma/events/fdt/gpio/gpu/graphics/hid/i2c/input/iommu/mailbox/manager/mmc/network/nvmem/pci/phy/pinctrl/platform/power/power_supply/remoteproc/reset/sensor/spi/thermal/usb/video/watchdog を無条件公開（`wireless` のみ `network` 連動）。`drivers/mod.rs` も全ドライバを無条件公開する。
- 個々のドライバは `driver_initcall!`/`early_initcall!` で自分を登録する。代表的には `drivers/pic/gic.rs:668`、`drivers/pic/plic.rs:559`、`drivers/uart/pl011.rs:382`、`drivers/virtio/pci.rs:486`、`drivers/usb/xhci/mod.rs:8100`、`drivers/graphics/simple_framebuffer.rs:391` など。feature による個別選択はない。
- `DeviceManager` はグローバル静的インスタンスで、デバイス/ドライバのマップ、優先度、deferred probe、PCI、FDT などを一元管理する（`device/manager.rs:210,223-300,308-310`）。クラス固有の型（audio/clk/dma/iommu/mailbox/nvmem/phy/pinctrl/usb など）を `device/manager.rs:63-80` で直接 import している。
- `start_prepared_kernel` はデバイス探索、`GraphicsManager`、割り込みコントローラ初期化を直列に呼ぶ（`lib.rs:901-962`）。USB CDC-NCM やネットワーク受信のように、ドライバが kernel task を生成して worker を回す箇所もある（`drivers/usb/cdc_ncm.rs:745-765`）。

**解釈**: 単一アプリ unikernel では「コンソール UART、必要ならタイマー/割り込み、アプリが使う 1〜2 個のドライバ」だけリンクしたいが、現状は feature もクレート境界もなく、全ドライバの登録コードが同じ crate に入る。またデバイスフレームワークは task/scheduler を前提にした worker を持つため、scheduler を外す場合は worker をポーリングや割り込み直処理に変える必要がある。

### 3.5 sched / task

**事実**

- `task` と `sched` は相互依存する。`task/mod.rs` は `sched::scheduler::{cleanup_zombie, ...}` を import し（`task/mod.rs:50-62`）、`sched/scheduler.rs` は `crate::task::{Task, ...}` を使う。
- `Task` は VFS/network/shield/environment/ABI/handle/event/timer/scheduler の状態を全部持つ（前掲）。`mytask()` は hardware CPU の per-CPU current task を引く（`task/mod.rs:4338-4351`）。`TaskPool`、`CURRENT_TASK_IDS`、`CURRENT_TASK_PTRS`、per-CPU キューはすべてプロセスグローバルである（`sched/scheduler.rs:71-79,1031-1059`）。
- 起動時に `/init` タスクを作り、scheduler に登録し、idle タスクを作って `start_scheduler()` する（`lib.rs:897-899,1121-1127`）。late initcall で task reaper worker も起動する（`sched/scheduler.rs:1029`）。
- Shield のアクセスチェックは `mytask()` が `None` の場合は許可に倒れる箇所が多い（例: `shield/access.rs:155-156`）一方、syscall ハンドラの多くは `mytask()` を前提にし、`syscall_dispatcher` は `mytask().unwrap()` する（`abi/mod.rs:692`）。

**解釈**: 単一タスクでは scheduler 自体は不要にできるが、`mytask()` を前提とする既存の fs/ipc/syscall/network/shield コードをそのまま呼ぶと、現在タスクがない経路で panic したり、逆に権限チェックが緩んだりする。最初から `Task` を作らずに済むよう、ライブラリ API を「明示的な実行コンテキストを受け取る」形にするか、単一タスク用の軽量 `CurrentContext` を用意する必要がある。crate 分割の観点でも task↔sched の循環を先に解く必要がある。

### 3.6 syscall 層

**事実**

- `syscall/mod.rs` の一枚の `syscall_table!`（`222-500`）が、task/fs/network/ipc/shield/environment/hypervisor/object などの全ハンドラを参照する。テーブルはマクロで単一の `match` に展開され、`syscall_handler_number()` が番号で直接分岐する（`syscall/macros.rs`）。
- Linux ABI は独自テーブルを `abi/linux/generic/mod.rs:636` 付近に持ち、Scarlet native は `syscall::syscall_handler` を呼ぶ（`abi/scarlet/aarch64.rs:713-724`）。XV6/Android もそれぞれ実装を持つ。
- ハンドラのシグネチャはほぼ `fn(&mut Trapframe) -> usize` で、`Trapframe` の引数/戻り値と PC 更新、`mytask()`、`copy_from_user` が前提（前掲）。

**解釈**: 直接関数呼び出し化する場合、既存の syscall ハンドラをそのまま呼ぶには偽の `Trapframe` と現在タスクが必要になり、これは「syscall 境界を関数呼び出しにした」ように見えても実装は trap モデルを引きずる。またテーブルが全サブシステムを参照するため、network/fs をコンパイルから外す障害にもなっている（3.1）。まずサブシステムごとの syscall 表モジュール（feature で登録）に分け、unikernel 用には必要な操作だけの Rust API（例: `scarlet::fs::open` 相当）を切り出す必要がある。

### 3.7 initcall 登録・リンク・グローバル状態

**事実**

- initcall はリンカセクションに入った関数ポインタを一括実行する方式で、登録側は `#[used]` の静的変数（`initcall/early.rs:17`、`driver.rs:41`、`late.rs:13`）。実行順はセクション（early → driver → late）とリンク順で、モジュール間の明示的な依存宣言やトポロジカル順序はない。
- 現在の 58 個の登録は無条件にコンパイルされ、`start_kernel`/`start_prepared_kernel` が各フェーズで走査する。BSP 側は `.scarlet_ksyms` の 65536 要素プレースホルダでシンボル表を確保している（`projects/aarch64-limine-microvm/bsp/src/main.rs:12-14`）。
- 静的外部モジュールの仕組みとして `[modules]` と `force_link()` はある（`modules/scarlet-module-prototype/src/lib.rs:5-13`、`docs/kernel/README.md:121-127`）。ただしこれは「追加モジュールをリンクする」仕組みで、カーネル内のサブシステムを外す/依存方向を切る仕組みではない。
- グローバルシングルトンは前掲のとおり多数あり、初期化順も `start_prepared_kernel` の直列コードに埋め込みになっている。

**解釈**: initcall の一括登録は「リンクされたら必ず実行」であり、unikernel では不要なドライバ/FS の initcall も走る（あるいは `#[used]` のせいでリンカ GC で落ちにくい）。また hosted と bare-metal でセクション名/収集実装が二重化している（`initcall/hosted.rs`、`initcall/{early,driver,late}.rs`）。initcall を別 crate 化し、unikernel では明示的な初期化リスト（必要なデバイスだけ）を呼ぶか、登録を feature/クレート選択に従わせる方式が必要。グローバルシングルトンは単一インスタンスの unikernel では実害が小さいが、crate 分割時に「誰が所有し、誰が初期化し、どの crate が参照してよいか」が曖昧になるため、コンテキスト構造体や trait で境界を切る必要がある。

## 4. モジュール化の切り方

### 4.1 方針（提案）

Unikraft が「ライブラリ群を設定で選び、アプリとリンクする」方式であることは既存の考え方であり、新しい発明ではない。Scarlet で目指すなら、Rust/Cargo では Kconfig 的な単一 feature ツリーより、**依存の向きが一方向のクレート群 + トップレベルの選択 feature** が自然である。重要なのはファイル分割より先に「依存の逆向き辺と循環」を壊すこと。

現状の代表的な循環・ハブ:

- `object::KernelObject` が `fs::FileObject`, `ipc::*`, `device::gpu::GpuObject`, `network::SocketObject` を中央 enum で参照し、`fs`/`ipc`/`device` 側も `KernelObject` や capability trait を使う。
- `shield` ↔ `fs` ↔ `task`（Shield の access が VfsNode/Task を参照、FS の trait が Shield 型を持つ、Task が両方を持つ）。
- `task` ↔ `sched`（Task が scheduler 関数を呼び、scheduler が Task を所有する）。
- `network` ↔ `task`/`executor`/`fs`/`ipc`（3.1 の各辺）。
- `device::manager` ↔ 各種デバイスクラス/ドライバ（manager が class 型を直接 import、ドライバが manager に登録）。
- `syscall` → 全サブシステム（一枚の syscall テーブル）。

### 4.2 crate 分割候補と依存の向き（提案）

| 候補 crate | 役割 | 依存先の案 | 主な分離作業 |
| --- | --- | --- | --- |
| `scarlet-base`（または `scarlet-sync` + `scarlet-env` + `scarlet-initcall`） | `environment` 定数、アドレス型、同期プリミティブ、パニック/print フック、initcall マクロと走査 | 外部 crate のみ | `sync`/`environment` から `fs`/`task` への参照除去、initcall の hosted/baremetal 差異の集約 |
| `scarlet-arch` | arch trait、AArch64/RISC-V の CPU/MMU/trap/timer/context、Limine 等 boot adapter | base | `arch` から `vm`/`device`/`task`/`timer` への逆参照を trait 化。まずは interface だけ切り出す |
| `scarlet-capability` / `scarlet-object-api` | `StreamOps`, `Selectable`, `ControlOps`, `MemoryMappingOps`, handle table の型、`KernelObject` の拡張点 | base | `object` の中央 enum をやめ、capability trait と object 登録/ハンドル変換の境界を作る。FS/network/IPC はこの API に依存 |
| `scarlet-device` | `Device`, `DeviceDriver`, `DeviceManager`, device class trait、FDT/platform 探索 | base, capability | `DeviceManager` から具体 class 型の直接 import を trait/registry に移す。`device/network` はここに含める |
| `scarlet-drivers-*`（uart, pic, virtio, pci, usb, mmc, gpu, ...） | 個別ドライバ。初期化は明示登録または initcall | device, arch, base | 各ドライバを feature/クレートに。USB CDC-NCM の network 依存は profile 注入または feature 化 |
| `scarlet-shield-api` / `scarlet-shield` | 認証情報、policy、アクセス制御。FS からはラベルフック trait 経由 | base, capability | `shield/access` から `VfsNode` 具体型を外し、inode security hook を trait にする。`FilePermission` の埋め込みを feature 化 |
| `scarlet-task` / `scarlet-execution` | 単一タスク用の最小実行コンテキストと、マルチタスク用の Task/イベント/待機 | base, arch, capability | まず `Task` を「コア状態」と「拡張状態（fs/network/shield/abi）」に分離。scheduler への直接呼び出しを trait/コールバックに |
| `scarlet-sched` | ランナーキュー、EEVDF/固定優先度、タイマー会計、idle/reaper | task-core, timer | task↔sched の循環解消後に crate 化 |
| `scarlet-fs-core` / `scarlet-fs-*` | VFS コアと各 FS ドライバ。必要なら syscall adapter | capability, device(block), shield-api | `VfsManager::new` の tmpfs 固定を除去。tmpfs の network/socket 依存を trait/feature 化。FS ドライバは個別クレートに |
| `scarlet-net-core` / `scarlet-socket-local` / `scarlet-net-ip` | socket 抽象、ローカル IPC、TCP/IP/ARP/ICMP、netlink、ドライバ連携 | capability, device-device-net, task-api | `local` を IP から分離。`Task.network`/`Environment.network` を task 拡張または注入に。VFS/tmpfs は socket 生成 hook 経由に |
| `scarlet-abi-*` | Scarlet native / Linux / Android / XV6 の ABI 実装 | syscall-core, task, fs/net/shield（任意） | `abi/mod.rs` の全公開を feature 化。ABI 登録 initcall も条件付きに |
| `scarlet-syscall`（または各サブシステムの syscall モジュール） | syscall 表の登録と ABI 向けアダプタ | 各サブシステムの任意 feature | 一枚の `syscall_table!` をサブシステム別に分割し、feature で登録を出し入れ |
| `scarlet-kernel` | 上記を feature で束ねるファサード、`start_kernel`/共通 boot、通常 OS プロファイル | 全任意クレート | 現在の `kernel` を最終的にこの形へ。宿主向け BSP と unikernel BSP は選択 feature を変える |

依存の向きは「base / arch / capability が下、device / fs / net / shield / task / sched が中、abi / syscall / kernel facade が上」。各下位クレートが上位（`crate::task` や `crate::fs`）を参照しないことをコンパイラに強制させる。

### 4.3 切る順序（提案）

一度に crate 分割するとコンパイル不能の範囲が大きすぎるため、次の順が現実的。

1. **単一 crate 内で逆向き辺を減らす（最優先）**
   - 任意 ABI を feature 化する: `abi-scarlet`（常時）/ `abi-linux` / `abi-android` / `abi-xv6`。`abi/mod.rs:25-28` の宣言、登録 initcall、syscall 表、`cfg` を整理する。Android は Linux に依存するので `abi-android` は `abi-linux` を要求する。Scarlet native だけならかなりのコードを外せる。
   - **network を 2 段に分ける**: まず `network::local` と socket の共通 trait を IP スタックから分離し、`ipc/syscall.rs`、`tmpfs`、`object`、ABI が「ローカル IPC」だけを参照できるようにする。そのうえで `Task.network`、`Environment.network`、`executor/syscall`、`NetworkManager::init`、`syscall` 表、`drivers/network|usb/cdc_ncm` を `feature = "network"` でゲートし、切った場合はソケット/ネットワーク syscall を stub にする。これが「network を外すとビルドできない」を実際に直す最小スライスになる（複数 PR に分けてよい）。
   - 個別ドライバ・個別 FS ドライバを feature 化する。まずコード量の大きい USB/XHCI、GPU、ext2、fat32、overlayfs、wireless などから。initcall は feature で消えることを確認する。
   - `shield` を no-policy で外せるようにする準備として、まず Task の Shield フィールドと ABI/VFS の直接呼び出しを小さな `security` インターフェースに寄せる。最初は `security/no-policy` feature で既存呼び出しを no-op/許可にしてもよい。
   - `mytask()` 依存を leaf（VFS/Shield/device 周辺）から減らすか、単一タスク用の `TaskContext` を注入できるようにする。既に `mytask() == None` を許容する Shield チェックもある（`shield/access.rs:155-156`）ので、この方向は既存コードと親和的。
   - initcall マクロを独立クレートへ移し、unikernel では「呼び出しリストを明示的に選ぶ」経路を用意する。少なくとも初期化フェーズをハードコードした `start_prepared_kernel` と切り離す。
2. **小さい crate から抽出する**
   - `scarlet-base`（sync/environment/initcall）→ `scarlet-arch` → `scarlet-capability` → `scarlet-device` → `scarlet-fs`/`scarlet-network`/`scarlet-shield` → `scarlet-task`/`scarlet-sched` → `scarlet-abi-*` → `scarlet-kernel` facade。
   - 最初のクレート抽出は `scarlet-initcall` や `scarlet-sync` のように依存が少ないものが安全。`object`/`task`/`fs` の分割は循環解消の設計が先で、時間がかかる。
3. **アプリ選択の仕組み**
   - カーネルの選択 feature を BSP/プロジェクトの `scarlet.toml` から渡す既存の仕組み（`projects/*/scarlet.toml` の `[bsp.kernel].features`）をそのまま使い、`unikernel` プロファイルでは `abi-linux=false`, `network=false`, `fs=false`, `shield=false`, `hypervisor=false` などにする。フィーチャ名が増えすぎるなら「crate 依存の有無」で表現する方が Cargo らしい。

**最初の一手の具体案（提案）**: 単独でレビュー可能な PR としては「任意 ABI の feature 化」または「network のローカル/IP 分離と `Task.network` の feature 化」が良い。前者は独立性が高く、後者は開発者の観測「network を外すとビルドできない」を直接解消し、その後の unikernel プロファイルの前提になる。両方とも新しい crate を作らずに単一 crate 内で完結できる。

## 5. 最小プロトタイプ案

### 5.1 目的とスコープ（提案）

最初のプロトタイプは AArch64・単一 CPU・単一アドレス空間・EL1 実行の「アプリを直接リンクした最小イメージ」とし、次の確認に絞る。

- アプリがカーネルのごく一部（`mem`/`pmm`/`vm` の boot ページテーブル、`arch`、`sync`、`earlycon`/UART、必要ならタイマー）と静的リンクされて起動し、`main` まで到達する。
- `Task`、`sched`、`syscall`、`abi`、`fs`/VFS、initramfs、`shield`、`network`、`hypervisor` を実行経路から外す（最終的にはコンパイルからも外す）。
- イメージサイズ、起動時間、実行時メモリをフル構成と比較可能にする。

具体的には新しいプロジェクト `projects/aarch64-limine-unikernel`（BSP）と feature `unikernel` を追加する案が分かりやすい。まず既存の `limine_entry()` と `BootInfo` は再利用し、`start_kernel` のメモリ準備（PMM、boot ページテーブル、ヒープ、FDT、early console）だけを共有した後、`unikernel_entry()` を呼ぶ分岐を入れる。フルの `limine` entry から `start_kernel` を呼ぶ構造は `arch/aarch64/boot/limine.rs:709-713` に固定なので、`#[cfg(feature = "unikernel")]` で分岐するか、BSP が直接呼ぶ新しい `limine_entry_unikernel` 相当を用意する。

### 5.2 何を残し、何を stub/drop するか（提案）

| 対象 | プロトタイプでの扱い | 理由・注意 |
| --- | --- | --- |
| `arch`（AArch64）、`mem`/PMM、`vm` boot/kernel ページテーブル、`sync`、`environment` | 残す | ブート、RAM 直接マップ、ヒープ、ロック、コンソールに必須。`kernel_vm_init` まで使うか boot ページテーブルのみで済ませるかは測って決める |
| ヒープ | 使うがサイズを縮小・設定可能に | 現状 512 MiB を物理連続で確保（`environment/layout64.rs:22`、`lib.rs:811-817`）。unikernel の RAM 要件を支配するので、feature/定数で減らす |
| `earlycon`/UART | 残す。最初は early console 直書きでよい | 通常の TTY/デバイスフレームワーク（`driver_initcall!` 登録）は使わない。`console` 出力は `print` フックを UART に繋ぐ |
| 割り込み/タイマー | 必要なら最小限残す。ベースラインはポーリングでも可 | 割り込みコントローラ登録・タイマー初期化は early/driver initcall と device manager に依存するため、最初は無効化し、必要になったら直接初期化する |
| `abi/*`、`syscall`、`executor` | drop（コンパイル対象から外す）。移行期は syscall 表を stub に | 単一アプリが EL1 で直接 API を呼ぶなら不要。既存 syscall 関数を残す場合も `Trapframe`/`mytask` を前提にしない新 API を作る |
| `fs`/VFS/initramfs/ELF ローダ | drop | 起動時にアプリは既にイメージ内にある。ファイル API が必要なら後で「埋め込み RO データ + 単純な read trait」を追加 |
| `shield` | drop または no-policy のみ。できれば feature でコンパイル除外 | 単一信頼アプリなのでまず no-policy。`security_subject=None` で通る箇所は既存コードでも多いが、Task/FS/ABI への型埋め込みの解消が必要 |
| `network` | drop。移行期は socket/network syscall を stub（エラー返却） | 3.1 の分離が前提。TCP/IP、ローカルソケット、veth、USB/virtio net ドライバを外す |
| `task`/`sched` | drop。単一タスク用の最小コンテキストだけ持つ | `/init` 用 Task、idle、reaper、task pool を起動しない。`mytask()` を呼ぶ API はプロトタイプでは使わないか、明示的 `Context` に置き換える |
| `device`/`drivers` | `DeviceManager` と自動探索は使わず、必要なドライバ関数だけ直接呼ぶ | まずはアプリが使う UART だけ。デバイスフレームワークを残すにしても、最低限の `device-core` だけをリンクする |
| `lsm` / 動的モジュール | drop（`.scarlet_ksyms` 注入も不要） | `init_kernel_symbols()` は `start_prepared_kernel` 前に呼ばれている（`lib.rs:731`）ので、unikernel 分岐では呼ばない |
| `hypervisor`、`gpu`、`usb`、`block`、`audio` 等 | drop | feature/クレート除外が整うまでは実行時に入らないよう起動経路から外し、サイズ計測は除外後のビルドで行う |

**単一タスクで既存 API を使う場合の注意（推測）**: `syscall_handler_number()` や既存の syscall ハンドラは `mytask()`、`copy_from_user`、`trapframe.increment_pc_next` を仮定するため、仮に `Trapframe` とスタブ Task を用意して直接呼んでも「Trap のないライブラリ OS」にはならない。プロトタイプでは syscall 層を経由せず、必要な機能を通常の Rust 関数として呼ぶ。ユーザアプリのバイナリ互換（既存 Scarlet ELF を EL0 で動かす）は別マイルストーンに分ける方が良い。

**アプリの組み込み方（提案）**: 最小例は BSP の `main.rs` に `#[used]` のアンカーを持つ `no_std` のアプリクレート（または BSP 内の `app` モジュール）をリンクし、`unikernel_entry()` からその `main()` を直接呼ぶ。リンカスクリプトは既存の `aarch64_limine.ld` をベースにし、アプリの `.text/.rodata/.data` を含める。カーネルの `#[panic_handler]` とアプリの panic 方針、スタック（BSP の `KERNEL_STACK`/`STACK_SIZE`）、ヒープの所有権を最初に決める必要がある。

### 5.3 計測方法

**提案**

- **イメージサイズ**:
  - 同じプロジェクト BSP・同じツールチェーン・同じ release 設定で、フル構成（既存 `aarch64-limine-full` または `microvm`）と unikernel 構成をビルドする。
  - カーネル ELF について `readelf -S` / `size -A` で `.text`, `.rodata`, `.data`, `.initcall`, `.trampoline`, `.scarlet_ksyms`, `.bss` を比較する。ディスク上の実サイズは ELF ファイルサイズと生成された Limine ブートイメージサイズの両方で記録し、`.bss`（NOLOAD）はファイルサイズに含めず、実行時 RAM とは別に報告する。
  - release と debug を混ぜない。strip の有無も明記する。除外したサブシステムのシンボルが残っていないか `nm`/`readelf -s` と initcall セクションのエントリ数で確認する（`#[used]` によりリンカ GC で落ちない可能性があるため、実際のセクション内容を見る）。
- **起動時間**:
  - タイマー初期化前でも読める AArch64 の `cntvct_el0`/`cntfrq_el0` を使い、`limine_entry` 冒頭、ページテーブル/ヒープ完了時、アプリ `main` 入口（または最初のコンソール出力）でカウンタを取得して差分を ns で出す。これにより QEMU プロセスの起動時間とゲスト内ブート時間を分けられる。
  - 併せてホスト側で QEMU 起動から既知のシリアルマーカーまでの壁時計も複数回測る。QEMU のバージョン、マシン種別、アクセラレーション（TCG/KVM）、CPU 数、メモリ量、コールド/ウォームを固定し、中央値と最小/最大を記録する。フル構成は `microvm`/`full` の `/init` 起動までと同じエンドポイントに揃えるか、エンドポイントの違いを明記する。
- **実行時メモリ**:
  - 起動直後の PMM 使用量、ヒープ予約サイズとピーク使用量、静的 `.bss` サイズを測る。特に現行の 512 MiB ヒープ予約（`environment/layout64.rs:22`）を縮小した場合の差を測る。
- **機能除外の確認**:
  - `--no-default-features` 相当の unikernel プロファイルでビルドが通ること、initcall 登録数、シンボル一覧に network/fs/ABI/shield のコードが残らないことを CI のチェックにできると再発を防げる。

## 6. リスクと未確認事項

### 6.1 測らないと分からないこと

- **リンカによるコード除去の実際**: initcall は `#[used]` の静的変数をリンカセクションに置くため、feature を切らずに単に実行経路から外してもコードサイズが減るとは限らない。`--gc-sections` や Rust の CGU 分割で実際にどれだけ落ちるか、ビルドして `readelf`/`nm` で確認する必要がある（本レポートでは未ビルド）。
- **各サブシステムのサイズ寄与**: network、Linux/Android ABI、FS ドライバ（特に ext2/fat32/overlayfs）、GPU/USB ドライバ、Shield がそれぞれどれだけの `.text`/`.rodata` を占めるかは計測しないと分からない。どの feature から切るかの優先順位はこの数字で決めるべき。
- **最小起動経路の実現可能性**: `start_kernel` から `start_prepared_kernel` を飛ばしてアプリへ入るとき、PMM/ヒープ/FDT/early console 以外に必要な初期化（例外ベクタ、FP/SIMD、MMU 属性、スタック、BSP の `KERNEL_STACK` サイズ）が足りるかは、実際に QEMU で動かして確認が必要。GPU/デバイス探索を飛ばした際の UART 出力経路も TTY/device manager 非依存にする必要がある。
- **割り込み・タイマーを残す場合の依存**: timer/UART/interrupt controller の初期化は現在 initcall と `DeviceManager` 経由の登録に結びついている（例: `drivers/pic/gic.rs:668`、`drivers/uart/pl011.rs:382`）。これらを直接初期化する最小コードの切り出し量と、割り込み有効化に必要な per-CPU 状態は未確認。
- **ヒープ 512 MiB の前提**: 現状の起動は 512 MiB の物理連続割り当てを必須にしている（`lib.rs:811-817`）。unikernel のターゲット RAM を小さくする場合、この定数の変更と、`talc` アロケータや各種初期確保がどれだけの最小ヒープを要求するか確認が必要。
- **ビルド・リンク設定**: BSP の `.cargo/config.toml` は `opt-level = 3` と `-C no-vectorize-*`、独自ターゲットを使う（`projects/aarch64-limine-microvm/bsp/.cargo/config.toml`）。release/LTO の有無、`build-std`、リンカスクリプトのセクション配置、`.scarlet_ksyms` 注入の有無がサイズと起動時間に与える影響を揃えて比較する必要がある。
- **既存 `mytask()` 利用箇所の実挙動**: `mytask()` が `None` のときに許可に倒れる Shield チェック（`shield/access.rs:155-156`）と、`unwrap()` する syscall 経路（`abi/mod.rs:692`）が混在している。単一コンテキストでどの API が安全に動くかは、各呼び出しを洗い出して実行確認する必要がある。

### 6.2 判断が必要なこと

- **unikernel の実行モデルの確定**: EL1 直接実行の Rust ライブラリ OS にするか、EL0 の単一ユーザタスクを残すか。前者を第一候補とするなら、既存の Scarlet ELF アプリ互換を初版のスコープに入れないことを明示する必要がある。
- **アプリの開発インターフェース**: kernel crate の `pub` API を直接使うのか、`scarlet_std` 相当の専用 `no_std` ランタイム/クレートを用意するのか。既存 `user/std` は syscall ベースなので、直接呼び出し用の新しい薄いランタイムが必要になる可能性が高い。
- **何を「標準機能」から外すか**: VFS、プロセス/スレッド、ネットワーク、Shield、動的モジュール（LSM）、マルチ CPU をそれぞれ「ベースライン必須」「オプションライブラリ」「切り離し対象」のどれにするか。特に Shield を no-policy で外すことは単一信頼アプリでは妥当だが、将来のマルチタスク/マルチテナント復活時にどう戻すか方針を決める必要がある。
- **feature とクレートのどちらを境界にするか**: 短期的には単一 crate の feature 追加が楽だが、feature の組み合わせ爆発と `cfg` の散在を避けるには、依存が少ないものからクレート化する方が長期的に良い。`abi-*` のように独立性の高いものは先にクレート化してもよい。
- **グローバルシングルトンの扱い**: 単一インスタンスの unikernel では現状のグローバルでも動くが、crate 分割とテスト容易性のためには初期化/所有権を明示するコンテキストへの移行が必要。どこまでを最初のプロトタイプで行うか決める必要がある。
- **`Task`/`sched` の循環解消の設計**: task の拡張状態（fs/network/shield/abi）を Task 構造体から外してサブシステム側のテーブルに置くのか、`Task` を trait で抽象化するのか。プロトタイプでは Task 自体を避けられるが、フル OS とコードを共有し続けるなら設計を決める必要がある。
- **initcall の今後**: 既存の `#[used]` リンカセクション方式を維持しつつ feature/クレート選択で登録を制御するのか、明示的な初期化レジストリに移行するのか。hosted のセクション名二重化も含めて決める必要がある。
- **ドライバの worker 依存**: CDC-NCM やネットワーク受信、CPU freq などが kernel task を生成する設計（例: `drivers/usb/cdc_ncm.rs:747-758`、`device/cpufreq.rs:711` の late initcall）。scheduler を外す unikernel で、こうしたドライバをポーリング/割り込み直処理に変えるか、そもそも対象外にするか決める必要がある。
- **既存研究との差分の確認**: Unikraft などのライブラリ OS が既に持つ「ライブラリ選択・単一アドレス空間・直接 API」の設計を再発明しないため、Scarlet 固有の資産（multi-ABI、Shield、環境/ビュー、既存ドライバ群）のうちどれを unikernel に持ち込む価値があるかを要求として整理する必要がある。

### 6.3 主なリスク

- 除外作業の途中で feature の組み合わせが増え、`cfg` の保守コストが急増する。コンパイル時間と CI マトリクスも増えるため、feature を増やす前にクレート分割を併走させる必要がある。
- 単一アドレス空間・EL1 実行にすると、現在の `copy_from_user` によるユーザポインタ検証、ページフォルト処理、ABI のエラー変換、syscall 監査、Shield の権限境界が前提から外れる。既存のセキュリティ/隔離テストの対象外になることに注意が必要。
- `KernelObject` enum や `Task` からサブシステムを外す変更はコンパイルエラーが広範に出る。段階移行中は feature ごとのビルドで壊れやすく、CI で少なくとも `full` と `unikernel` の 2 プロファイルを回す必要がある。
- ドライバや FS の遅延初期化・worker・deferred probe は `DeviceManager` と scheduler に強く依存する。これらを外した経路では、同じドライバが動かない/初期化されないという実行時問題が起きやすい。
- `#[used]` initcall が残る間はコードサイズが期待どおり減らない可能性があり、その場合は initcall マクロの変更とリンカスクリプトの `KEEP`/GC 戦略の見直しが必要になる。
- 単一アプリ・単一アドレス空間ではマルチタスクや fault isolation がないため、アプリのバグがカーネル全体を落とす。これは unikernel の一般的な性質であり、用途（専用アプライアンス、組み込み、検証用途）を明確にしないと通常の Scarlet と混同されるリスクがある。

---

**結論:** Scarlet の unikernel mode は「単一アプリを選択したカーネルライブラリ群に静的リンクし、単一アドレス空間・直接関数呼び出しで動かす構成」と定義するのが妥当であり、現状の最大の障害は network を含む単一 crate の無条件依存・Shield と FS/task の相互結合・全ドライバ/ABI の一括登録なので、任意 ABI の feature 化と network のローカル/IP 分離を最初の一手として、依存方向を一方向にしたクレート分割へ段階的に進めるべきである。
