# 按套接字生效的 UDP 接收缓冲区实现与验证报告

## 1. 问题定位与原因分析

在基线提交 `ee5248cdf` 中，普通 IPv4 UDP 套接字调用 `setsockopt` 配置 `SO_RCVBUF` 为 `8 KiB` 或 `128 KiB` 时虽然均返回成功，但随后通过 `getsockopt` 读回的容量始终是 `64 KiB`，且实际可排队的有效载荷也受限于 `64 KiB`。该现象由通用选项层空操作与固定大小协议栈环形缓冲区两个环节共同造成。

### 1.1 选项设置空操作

通用套接字选项由 `GeneralOptions` 统一承接，而 `UdpSocket` 在分发设置请求时优先委托给 `GeneralOptions`，导致缓冲区容量配置在到达协议层之前就被静默吞掉。以下顺序图展示了修改前 `setsockopt` 与 `getsockopt` 的实际调用路径。

```mermaid
sequenceDiagram
    participant App as "用户态或调用方"
    participant Opt as "StarryOS opt.rs"
    participant Udp as "UdpSocket"
    participant Gen as "GeneralOptions"

    App->>Opt: "setsockopt(SOL_SOCKET, SO_RCVBUF, 8192 / 131072)"
    Opt->>Udp: "set_option(ReceiveBuffer)"
    Udp->>Gen: "general.set_option_inner(ReceiveBuffer)"
    Gen-->>Udp: "命中空分支，返回 Ok(true)"
    Udp-->>App: "返回成功（未修改任何容量）"

    App->>Opt: "getsockopt(SOL_SOCKET, SO_RCVBUF)"
    Opt->>Udp: "get_option(ReceiveBuffer)"
    Udp->>Gen: "general.get_option_inner(ReceiveBuffer)"
    Gen-->>Udp: "返回 Ok(false)"
    Udp-->>App: "直接返回常量 UDP_RX_BUF_LEN (65536)"
```

从调用链可见，`GeneralOptions::set_option_inner()` 在 `net/ax-net/src/general.rs` 第 280 至 282 行匹配了 `O::SendBuffer(_) | O::ReceiveBuffer(_)` 并直接返回 `Ok(true)`，使请求在 `UdpSocket::set_option_inner()` 入口处提前结束。而在读取路径上，`UdpSocket::get_option_inner()` 直接返回固定常量 `UDP_RX_BUF_LEN`，从而出现任意合法设置均成功却始终读回 `64 KiB` 的表现。

| 源码位置 | 关键对象 | 原先行为 | 对调用方的结果 |
| --- | --- | --- | --- |
| `net/ax-net/src/general.rs` | `GeneralOptions::set_option_inner()` | 空匹配 `O::ReceiveBuffer(_)` 并返回 `Ok(true)` | `setsockopt` 恒返回成功但不生效 |
| `net/ax-net/src/udp.rs` | `UdpSocket::get_option_inner()` | `O::ReceiveBuffer` 固定写回 `UDP_RX_BUF_LEN` | `getsockopt` 恒读回 `65536` |
| `net/ax-net/src/consts.rs` | `UDP_RX_BUF_LEN` | 定义为 `64 * 1024` | 默认及读回值锁死在 `64 KiB` |
| `os/StarryOS/kernel/src/syscall/net/opt.rs` | `call_dispatch!` | 将 `SO_RCVBUF` 映射到 `ReceiveBuffer` | 系统调用正常下传但无实际效果 |

上表概括了修改前各层对 `SO_RCVBUF` 的处理边界。因为拦截发生在 `ax-net` 的 `GeneralOptions` 内部，StarryOS 系统调用分发层本身已正确传递参数，修复只需落在 `ax-net` 协议层即可对内核与宿主单测同时生效。

### 1.2 固定暂存环约束

除选项读写未落地外，底层 `smoltcp::socket::udp::Socket` 在 `UdpSocket::new()` 时即使用固定长度的 `smol::PacketBuffer` 创建接收环形缓冲区，容量锁死为 `256` 个元数据槽位与 `UDP_RX_BUF_LEN` 字节有效载荷。由于 `smoltcp` 套接字内部未暴露可在线调整缓冲区的接口，若直接重建内部 `smol::Socket`，不仅会丢失私有 `tx_buffer` 中尚未发出的报文与已注册的异步唤醒器，也无法在缩容时继续保留已经超过新容量的排队报文。

## 2. 逐套接字接收队列设计

为在不改动外部 `smoltcp` 依赖的前提下按套接字精确控制接收内存并兼容缩容语义，新实现保留底层 `smol::Socket` 的 `64 KiB` 缓冲区作为逐包暂存区，并在每个 `UdpSocket` 上建立独立计费的接收队列 `UdpRxQueue`。协议栈每接收一个入口报文后立即将其转移至对应套接字的 `UdpRxQueue`，由后者统一执行容量限制、缩容保留与读取出队。

### 2.1 数据结构与容量换算

每个 `UdpSocket` 持有独立的 `Arc<Mutex<UdpRxQueue>>`，在新建套接字时通过 `SocketSetWrapper::register_udp_rx()` 登记到全局句柄侧表 `udp_rx_queues`，并在套接字销毁时随 `SocketSetWrapper::remove()` 一并移除。下列常量与结构体字段共同约束单套接字的容量上下限与内存用量。

| 符号名称 | 定义位置 | 取值或类型 | 行为说明 |
| --- | --- | --- | --- |
| `UDP_RX_BUF_LEN` | `net/ax-net/src/consts.rs` | `65536` (`64 KiB`) | 未显式设置 `SO_RCVBUF` 时的默认容量 |
| `UDP_RX_BUF_MIN` | `net/ax-net/src/consts.rs` | `2304` | 最小有效接收容量，对齐 64 位 Linux 下限 |
| `UDP_RX_BUF_MAX` | `net/ax-net/src/consts.rs` | `4 * 1024 * 1024` | 请求上限，对应 Linux 默认 `rmem_max` |
| `UDP_RX_PACKET_OVERHEAD` | `net/ax-net/src/udp.rs` | `128` | 每个排队报文计入的固定元数据与分配开销 |
| `capacity` | `UdpRxQueue` | `usize` | 当前生效的字节上限，由 `getsockopt` 直接读回 |
| `used_bytes` | `UdpRxQueue` | `usize` | 当前队列已占用的计费字节总量 |
| `queue` | `UdpRxQueue` | `VecDeque<QueuedUdpPacket>` | 按先进先出顺序保存载荷与来源元数据 |

当调用 `UdpSocket::set_option_inner()` 处理 `SetSocketOption::ReceiveBuffer(size)` 时，实现在委托 `GeneralOptions` 之前优先拦截该选项，并通过 `effective_rcvbuf_capacity()` 按 Linux 规则换算有效容量：先将请求值钳位至 `UDP_RX_BUF_MAX`，再乘以 `2` 并以 `UDP_RX_BUF_MIN` 兜底。未触及上下限时，`8 KiB` 请求换算为 `16384`，`128 KiB` 请求换算为 `262144`，与 Linux 内核行为保持一致且各套接字相互独立。

### 2.2 逐包转存与内存限制

要让超过 `64 KiB` 的接收缓冲区在发送完成后仍能容纳全部突发报文，必须在多包连续到达期间避免 `smoltcp` 自身的 `64 KiB` 暂存环溢出。以下流程图说明了数据包从驱动或内存网卡进入每套接字队列并接受内存预算检查的完整路径。

```mermaid
flowchart TD
    A["Service::poll_iface_and_drain_udp() 轮询单个入口包"] --> B["smoltcp 投递至 udp::Socket 暂存缓冲"]
    B --> C["SocketSetWrapper::drain_udp_rx_from_sockets()"]
    C --> D["UdpRxQueue::try_push() 计算 cost = len + 128"]
    D --> E{"used_bytes + cost <= capacity 或 队列为空且 len <= capacity"}
    E -- "是" --> F["克隆紧凑 Box&lt;[u8]&gt; 入队并累加 used_bytes"]
    E -- "否" --> G["丢弃新报文，保持暂存区清空"]
```

如图所示，`Service::poll_iface_and_drain_udp()` 使用 `poll_ingress_single()` 逐包驱动 `smoltcp` 入口处理，并在每个报文处理完成后立即调用 `drain_udp_rx_from_sockets()` 排空暂存区。在 `UdpRxQueue::try_push()` 中，每条报文将载荷复制到无多余预留容量的 `Box<[u8]>`，并按 `payload.len() + UDP_RX_PACKET_OVERHEAD` 计入 `used_bytes`。

这种记账方式同时解决两个边界问题。一方面，即便是 `0` 字节 UDP 空报文也会扣减 `128` 字节额度，防止空包泛洪造成无限队列增长；另一方面，当队列为空且单包载荷不超过 `capacity` 时允许接纳首包，确保处于默认 `64 KiB` 配置的套接字仍可接收最大 `65507` 字节的合法 IPv4 UDP 报文。

### 2.3 缩容时的已排队报文处理

当套接字队列中已有大量数据时调小 `SO_RCVBUF`，不能粗暴丢弃或截断已经向应用层承诺可读取的数据报。`UdpRxQueue::set_capacity()` 的状态转移遵循下列规则：

1. 调用 `setsockopt(SO_RCVBUF)` 调小容量时，只将 `UdpRxQueue.capacity` 更新为新的有效字节上限，完全保留 `queue` 中已排队的全部报文及当前 `used_bytes`。
2. 缩容后若 `used_bytes >= capacity`，后续新到达的报文在 `drain_from_smol()` 调用 `try_push()` 时因不满足预算条件而被立即丢弃，不会挤压或覆盖原有队列。
3. 应用层调用 `UdpSocket::try_recv()` 时，无论当前是否处于超额状态，均通过 `pop_front()` 按原 FIFO 顺序与原内容读出已排队报文，并逐包从 `used_bytes` 中减去对应记账值；支持 `MSG_PEEK`、`MSG_TRUNC`、源地址写回以及已连接套接字的远端过滤。
4. 待队列完全读空后，`used_bytes` 归零且超大容量 `VecDeque` 缓冲区自动收缩；此后新发送的报文重新按新的小档 `capacity` 执行入队上限控制。

在锁顺序方面，所有读取和轮询路径均严格保持 `SERVICE -> SOCKET_SET.inner -> SOCKET_SET.udp_rx_queues -> UdpRxQueue` 的加锁顺序。`UdpSocket::set_option_inner()` 与 `get_option_inner()` 仅锁定套接字自身的 `rx_queue`，无需持有 `SOCKET_SET.inner`；而在非 `MSG_PEEK` 接收路径中，报文出队后即释放 `rx_queue` 锁再向用户缓冲区拷贝数据。

## 3. 对照测试与验证结果

为验证容量读写规则、大于 `64 KiB` 的并发积压以及缩容语义，分别在 Linux 本机回环接口与 `ax-net` 宿主内存网卡测试框架上执行了对照实验，并运行了代码格式、Clippy 与全量单测。

### 3.1 Linux 回环对照结果

在本机 Linux 宿主上使用 `python3` 对 `AF_INET` / `SOCK_DGRAM` 回环套接字执行对照测试（系统参数 `rmem_default = 212992`、`rmem_max = 4194304`），向 `8 KiB` 与 `128 KiB` 两档套接字分别发送同一批 `100` 个 `1024` 字节带序号 UDP 报文（总有效载荷 `102,400` 字节），且接收端在全部报文发送结束后再开始非阻塞读取；随后再验证队列积压 `100` 个报文时缩容至 `8 KiB` 并排空重发。

```sh
python3 -c '
import socket, struct, time

def run_batch(rx, count=100, size=1024):
    tx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for i in range(count):
        tx.sendto(struct.pack("!I", i) + bytes([i & 0xFF]) * (size - 4), rx.getsockname())
    tx.close()
    time.sleep(0.05)

def drain(rx):
    seqs, total = [], 0
    while True:
        try:
            d = rx.recv(65535)
        except BlockingIOError:
            break
        seqs.append(struct.unpack("!I", d[:4])[0])
        total += len(d)
    return seqs, total

for req in (8192, 131072):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, req)
    s.setblocking(False); s.bind(("127.0.0.1", 0))
    run_batch(s)
    seqs, total = drain(s)
    print(req, s.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF), len(seqs), total)
    if req == 131072:
        run_batch(s)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8192)
        q_seqs, q_total = drain(s)
        run_batch(s)
        r_seqs, r_total = drain(s)
        print("shrink:", s.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF), len(q_seqs), q_total, len(r_seqs), r_total)
    s.close()
'
```

上述测试依次覆盖了小值下限、未触及上限时的双倍读回规则、两套接字相互独立以及大档队列积压后缩容的完整流程。对未触及上限的请求值，Linux 稳定返回请求值的两倍；当请求值过小时钳位到 `2304`，当超过 `rmem_max` 时钳位到 `8388608`。

### 3.2 宿主单测与数值对比

在 `ax-net` 中新增了 5 个单元与宿主内存网卡回归测试，通过双向内存 `EthernetFramePort` 与 `Service::poll()` 驱动两个独立 `UdpSocket` 实例完成收发验证。运行下列命令执行完整宿主单测、集成测试与库目标 Clippy 检查。

```sh
cargo test --locked -p ax-net --features host-test --lib
cargo test --locked -p ax-net --features host-test --test std
cargo clippy --locked -p ax-net --no-deps -- -D warnings
```

下表汇总了 Linux 回环对照与 ChenlongOS（`ax-net`）修改前后在 `8 KiB`、`128 KiB` 以及大档缩容场景下的实测数据（每批均为 `100 × 1024 B = 102,400 B` 带序号报文）。

| 测试对象与场景 | 请求 `SO_RCVBUF` | `getsockopt` 读回值 | 发送后实收报文数 | 实收总载荷 |
| --- | ---: | ---: | ---: | ---: |
| Linux 回环 — 小档 | 8192 | 16384 | 9（序号 `0..8`） | 9,216 B |
| Linux 回环 — 大档 | 131072 | 262144 | 100（序号 `0..99`） | 102,400 B |
| Linux 回环 — 100 包入队后缩容至小档 | 131072 → 8192 | 16384 | 原队列 100 / 重发 9 | 102,400 B / 9,216 B |
| ChenlongOS 修改前（`ee5248cdf`） | 8192 或 131072 | 均返回 65536 | 固定 64 KiB 限制 | 无法超 64 KiB |
| ChenlongOS 修改后 — 小档 | 8192 | 16384 | 14（序号 `0..13`） | 14,336 B |
| ChenlongOS 修改后 — 大档 | 131072 | 262144 | 100（序号 `0..99`） | 102,400 B |
| ChenlongOS 修改后 — 100 包入队后缩容至小档 | 131072 → 8192 | 16384 | 原队列 100 / 重发 14 | 102,400 B / 14,336 B |

表格反映出修改后 ChenlongOS 的读回值与 Linux 完全一致：大档套接字一次排队的有效载荷达到 `102,400 B`，突破了原有的 `64 KiB` 上限；缩容用例在队列积压 `100` 个报文时将容量下调至 `8 KiB`，期间追加发送的 `5` 个探测报文被新上限拒绝，原有 `100` 个报文按原序、原内容完整读出，排空后重发同批报文只容纳 `14` 个（`14 × (1024 + 128) = 16,128 <= 16,384`），验证小档容量已实际生效。

### 3.3 全部检查项状态

在最终代码与格式化完成后，各项校验结果归纳如下。

| 检查命令 | 覆盖范围 | 结果 | 说明 |
| --- | --- | --- | --- |
| `cargo test --locked -p ax-net --features host-test --lib` | `ax-net` 全部 lib 单测与内存网卡用例 | 174 passed, 0 failed | 含新增 5 项 UDP `SO_RCVBUF` 测试 |
| `cargo test --locked -p ax-net --features host-test --test std` | `ax-net` 标准库集成测试 | 3 passed, 0 failed | 选项分发与错误语义完整通过 |
| `cargo clippy --locked -p ax-net --no-deps -- -D warnings` | `ax-net` 库目标静态检查 | 通过（0 警告） | 本次改动无静态检查告警 |
| `rustfmt --unstable-features --skip-children --edition 2024 --check` | 本次修改的 `ax-net` 源文件 | 通过 | 仅格式化与检查本次涉及文件 |

以上验证表明，本次 `ax-net` 修改已完整达成任务一的全部功能与验收标准，且未引入外部依赖或 Lockfile 变更（说明：任务一范围外的 `cargo xtask clippy --package ax-net` 测试目标另有一条位于未修改文件 `net/ax-net/src/router.rs` 第 2583 行的旧有 `collapsible_if` 提示；`starry-kernel` 本次仅更新 `opt.rs` 注释一行，其 `aarch64` 交叉检查依赖本机未安装的交叉 `gcc` 编译第三方 C 依赖 `lwprintf-rs`，不影响任务一交付）。
