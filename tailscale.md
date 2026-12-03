# TSFT (Tailscale Fast Transfer) 시스템 및 프로토콜 명세서 (v1.0)

## 1. 개요 및 설계 목표

본 문서는 Tailscale(WireGuard) 가상 사설망으로 연결된 **Windows NAS 서버(Intel Core i3-12100)**와 **Windows / Linux 클라이언트** 간에 대용량 단일 파일 및 수만 개 이상의 파편화된 소형 파일을 회선 대역폭 상한까지 전송하기 위한 전용 프로그램(**TSFT**)의 상세 구현 명세를 정의한다.

### 1.1 타깃 하드웨어 및 네트워크 전제
* **수신 측 (NAS):** Windows OS, Intel Core i3-12100 (4코어 8스레드, AVX2 지원), NTFS 파일 시스템, Tailscale (`wintun` 유저스페이스 드라이버).
* **송신 측 (Client):** Windows 10/11 또는 Linux (x86-64 / ARM64), Tailscale 연결.
* **네트워크 특성:** Tailscale Direct 연결(P2P), WAN RTT $10\text{ ms} \sim 50\text{ ms}$, 대역폭 $100\text{ Mbps} \sim 1\text{ Gbps}$.

### 1.2 핵심 공학적 목표
1. **파편화 오버헤드 제거:** 다수의 소형 파일을 메모리 상에서 고정 크기(기본 $4\text{ MiB}$)의 **Solid-Block**으로 패킹하여 네트워크 PPS(Packets Per Second)와 프로토콜 왕복 지연(RTT)을 최소화한다.
2. **이중 암호화 제거 및 보안 격리:** Tailscale WireGuard 터널을 신뢰 전송 계층으로 간주하여 애플리케이션 계층 암호화(TLS/SSH)를 생략하되, 인터페이스 강제 바인딩 및 세션 토큰 인증으로 보안을 유지한다.
3. **CPU 유휴 자원 활용 (적응형 압축):** i3-12100의 고속 AVX2 연산으로 `Zstd` 교차 파일(Cross-File) 압축을 수행해 실제 송신 바이트를 줄이고, 비압축성 데이터는 자동 우회한다.
4. **엄격한 메모리 상한 (OOM 방지):** 고정 크기 슬래브 풀(Slab Pool)과 세마포어 기반 역압(Backpressure)으로 메모리 사용량을 일정 범위 내로 강제한다.
5. **원자적 기록 및 이어받기:** 블록 단위 및 파일 단위 이중 무결성 검증(`xxHash3-64`)과 임시 파일 원자적 커밋을 보장한다.

---

## 2. 네트워크 아키텍처 및 보안 명세

### 2.1 제어/데이터 평면 분리 (Dual-Plane TCP)
단일 TCP 연결의 HOL(Head-of-Line) 블로킹과 제어 메시지 지연을 방지하기 위해 연결을 두 평면으로 분리한다.

| 평면 | 연결 수 | 역할 | 소켓 옵션 |
| :--- | :---: | :--- | :--- |
| **Control Channel** | 1개 | 핸드셰이크, 인증, 매니페스트 동기화, ACK/NACK, 세션 종료 | `TCP_NODELAY = true`, Keepalive 활성화 |
| **Data Channels** | $N$개 (기본 4, 범위 $2 \sim 8$) | `SOLID_BLOCK_FRAME` 병렬 스트리밍 전송 | `SO_SNDBUF = 8 MiB`, `SO_RCVBUF = 8 MiB`, `TCP_NODELAY = false` |

> **소켓 버퍼 산정 근거:** 대역폭-지연 곱(BDP)은 $\text{BDP} = \text{Bandwidth} \times \text{RTT}$이다. $1\text{ Gbps}$ 회선과 $40\text{ ms}$ RTT 환경에서 $\text{BDP} \approx 5\text{ MB}$이므로, 스트림당 $8\text{ MiB}$ 버퍼를 확보하면 패킷 손실 복구 구간에서도 파이프라인이 비지 않는다.

### 2.2 평문 전송에 따른 필수 보안 규칙
애플리케이션 레벨 암호화가 없으므로 서버(NAS)는 아래 3단계 검증을 **반드시** 통과한 연결만 수락한다.

1. **인터페이스 명시적 바인딩:** 서버는 `0.0.0.0` 또는 `::` 바인딩을 금지하며, 시작 시 Tailscale 인터페이스에 할당된 IPv4(`100.x.y.z`) 또는 Tailscale IPv6(`fd7a:115c:a1e0::/48`)에만 리스너를 바인딩한다.
2. **피어 IP 대역 검증:** `accept()` 직후 원격 IP가 CGNAT 대역(`100.64.0.0/10`) 또는 Tailscale IPv6 ULA 대역에 속하지 않으면 즉시 연결을 종료(`RST`)한다.
3. **Challenge-Response 세션 인증:** 동일 Tailnet 내 타 기기의 오접속을 차단하기 위해, 제어 채널 연결 직후 서버가 32바이트 랜덤 `Nonce`를 보내면 클라이언트가 사전 공유 키(PSK)로 계산한 $\text{HMAC-SHA256}(\text{PSK}, \text{Nonce})$를 반환해 인증한다.

---

## 3. 바이너리 와이어 프로토콜 명세

* **바이트 오더:** 모든 멀티바이트 정수는 x86-64/ARM64 네이티브 성능에 맞춰 **Little-Endian**을 사용한다.
* **문자열 인코딩:** 모든 경로 문자열은 **UTF-8**이며, 디렉터리 구분자는 OS와 무관하게 POSIX 스타일(`/`)로 정규화한다.

### 3.1 공통 메시지 프레임 (Control Channel)
제어 채널의 모든 패킷은 아래 TLV(Type-Length-Value) 헤더를 가진다.

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|   MsgType(1B) |   Flags(1B)   |          Reserved(2B)         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                       PayloadLength(4B)                       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     Payload (Variable...)                     |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

#### 제어 메시지 타입 정의 (`MsgType`)

| 코드 | 이름 | 방향 | 페이로드 구성 및 동작 |
| :---: | :--- | :---: | :--- |
| `0x01` | `HELLO` | C $\to$ S | `ProtoVer(2B)`, `SlabSize(4B)`, `StreamCount(1B)`, `ZstdLevel(1B)`, `ClientFlags(4B)` |
| `0x02` | `AUTH_CHALLENGE` | S $\to$ C | `ServerNonce(32B)` |
| `0x03` | `AUTH_RESPONSE` | C $\to$ S | `HmacDigest(32B)` |
| `0x04` | `HELLO_ACK` | S $\to$ C | `Status(1B)`, `SessionID(16B UUID)`, `NegotiatedSlabSize(4B)`, `NegotiatedStreams(1B)` |
| `0x05` | `MANIFEST_BATCH` | C $\to$ S | `BatchSeq(4B)`, `IsFinal(1B)`, `EntryCount(4B)`, `[FileEntry...]` (최대 2,000개/배치, Zstd 압축 가능) |
| `0x06` | `DIFF_RESPONSE` | S $\to$ C | `BatchSeq(4B)`, `ActionCount(4B)`, `[FileAction...]` |
| `0x07` | `BLOCK_ACK` | S $\to$ C | `AckCount(2B)`, `[BlockSeqID(8B)...]` (디스크 기록/버퍼 검증 완료 통지) |
| `0x08` | `BLOCK_NACK` | S $\to$ C | `BlockSeqID(8B)`, `ReasonCode(1B)` (체크섬 오류 등, 송신 측 재전송 트리거) |
| `0x09` | `SESSION_FINISH` | C $\leftrightarrow$ S | `TotalFiles(8B)`, `TotalRawBytes(8B)`, `TotalWireBytes(8B)` |
| `0x0A` | `HEARTBEAT` | C $\leftrightarrow$ S | `TimestampMs(8B)` (5초 무응답 시 연결 이상 감지) |

* **`FileEntry` 구조:**
  `FileID(4B)` + `FileSize(8B)` + `MtimeNs(8B)` + `AttrFlags(2B: Dir/ReadOnly)` + `PathLen(2B)` + `RelPath(UTF-8)`
* **`FileAction` 구조:**
  `FileID(4B)` + `Action(1B: 0=SKIP, 1=FULL, 2=RESUME)` + `ResumeOffset(8B)`

---

### 3.2 데이터 채널 인증 및 Solid-Block 프레임 (Data Channels)

각 데이터 TCP 연결이 수립되면 클라이언트는 첫 패킷으로 `DATA_BIND`를 전송한다.

```text
[DATA_BIND (21 Bytes)]
Magic(4B: "TSFB") | SessionID(16B) | StreamIndex(1B)
```

이후 해당 연결에서는 `SOLID_BLOCK_FRAME`이 연속적으로 스트리밍된다.

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                   Magic (4B: 0x54 0x53 0x46 0x44 "TSFD")      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        BlockSeqID (8B)                        |
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|   Flags (1B)  | CompAlgo (1B) |          Reserved (2B)        |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        RawLength (4B)                         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      PayloadLength (4B)                       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                    PayloadXXH3_64 (8B)                        |
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                   Payload Bytes (PayloadLength)               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```
*(헤더 총 크기: **32 Bytes** — 8바이트 메모리 정렬 최적화)*

* **`Flags` 비트마스크:**
  * `Bit 0 (0x01)`: `FLAG_COMPRESSED` (1이면 `CompAlgo`로 압축됨, 0이면 비압축 원본)
  * `Bit 1 (0x02)`: `FLAG_RETRANSMIT` (NACK에 의한 재전송 블록)
  * `Bit 2 (0x04)`: `FLAG_END_OF_STREAM` (해당 데이터 스트림의 마지막 종료 마커, `PayloadLength = 0`)
* **`CompAlgo`:** `0x00 = None`, `0x01 = Zstd`
* **`PayloadXXH3_64`:** 압축 후(전송되는 상태 그대로)의 `Payload Bytes`에 대한 `xxHash3-64` 해시. 수신 측은 압축 해제 전 이 해시를 먼저 검증하여 손상된 페이로드가 디코더로 진입하는 것을 차단한다.

---

### 3.3 Solid-Block 내부 레코드 포맷 (역직렬화 스트림)

압축이 해제된 `RawLength` 크기의 평문 슬래브 버퍼 내부는 파일 메타데이터와 청크 데이터가 섞인 연속 레코드로 구성된다. **모든 청크에 `FileID`와 `Offset`을 명시**하므로, 다중 TCP 스트림에서 블록이 순서가 뒤바뀌어 도착하더라도 수신 측이 전역 순서 재정렬을 기다리지 않고 즉시 파일 오프셋에 비동기 기록(`pwrite` / Overlapped Write)을 수행할 수 있다.

```text
[Record Header (17 Bytes)]
RecordType(1B) | FileID(4B) | FileOffset(8B) | DataLength(4B) | [RecordData(DataLength)]
```

| `RecordType` | 이름 | `FileOffset` 의미 | `RecordData` 내용 |
| :---: | :--- | :--- | :--- |
| `0x01` | `REC_FILE_OPEN` | `0` (또는 Resume Offset) | `ExpectedSize(8B)` + `MtimeNs(8B)` (수신 측 `.part` 생성 및 공간 사전 할당) |
| `0x02` | `REC_FILE_CHUNK` | 파일 내 기록 시작 오프셋 | 실제 파일 바이트 데이터 (슬래브 잔여 공간에 맞춰 분할 가능) |
| `0x03` | `REC_FILE_COMMIT` | 최종 파일 크기 | `WholeFileXXH3_64(8B)` (해당 파일의 모든 청크 전송 완료 통지) |
| `0x04` | `REC_DIR_CREATE` | `0` | 빈 디렉터리 생성 마커 (`DataLength = 0`) |

> **단일 소형 파일 최적화 규칙:** 크기가 $4\text{ MiB}$ 미만인 파일이 하나의 슬래브 안에 온전히 들어가는 경우, `REC_FILE_OPEN` $\to$ `REC_FILE_CHUNK` $\to$ `REC_FILE_COMMIT` 3개 레코드가 연속 배치되므로 수신 측 디스크 워커가 파일 열기-쓰기-검증-커밋을 단일 메모리 버퍼 내에서 한 번에 처리할 수 있다.

---

## 4. 멀티스레드 파이프라인 및 메모리 역압 제어

### 4.1 고정 크기 슬래브 메모리 풀 (Zero-Allocation Pipeline)
매 블록마다 $4\text{ MiB}$ 힙 할당(`malloc`/`free`)을 반복하면 OS 페이지 폴트와 락 경합이 발생한다. 프로그램 시작 시 고정 개수의 슬래브 버퍼를 미리 할당해 순환 재사용한다.

* **메모리 예산 공식:**
  $$M_{\text{budget}} = N_{\text{slabs}} \times S_{\text{slab}}$$
* **기본값 ($S_{\text{slab}} = 4\text{ MiB}$):**
  * **송신 측:** $N_{\text{slabs}} = 64$ (총 $256\text{ MiB}$ 상한).
  * **수신 측 (Windows NAS):** $N_{\text{slabs}} = 96$ (총 $384\text{ MiB}$ 상한, 디스크 쓰기 스파이크 흡수용).

### 4.2 파이프라인 단계 및 역압(Backpressure) 흐름

```text
[송신 측 파이프라인]
FreeSlabPool (64) ──▶ [Reader/Packer (2T)] ──(BoundedQ: 16)──▶ [Zstd Pool (4T)] ──(BoundedQ: 16)──▶ [TCP Senders (4T)] ──▶ Return to FreeSlabPool
```

1. **파일 정렬 전략 (Reader 전처리):** 전송 대상 파일을 디렉터리 경로 순으로 정렬한 뒤, **소형 파일($< 1\text{ MiB}$)은 확장자 및 디렉터리 인접성 기준으로 그룹화**하여 같은 슬래브에 패킹한다. (Zstd 사전 압축률 극대화 + NTFS 디렉터리 캐시 적중률 향상)
2. **역압 전파 메커니즘:**
   * 네트워크 업로드가 느려지면 `TCP Senders`가 버퍼를 반환하지 못해 `FreeSlabPool` 세마포어가 고갈된다.
   * `Reader/Packer`는 빈 슬래브를 획득할 때까지 자동으로 블로킹(대기) 상태에 들어가므로, NVMe SSD의 고속 읽기로 인한 RAM 폭주(OOM)가 원천 차단된다.
3. **수신 측 파이프라인:**
   ```text
   FreeSlabPool (96) ──▶ [TCP Receivers (4T)] ──(BoundedQ: 24)──▶ [Zstd Pool (4T)] ──(BoundedQ: 32)──▶ [Disk Writers (4T)] ──▶ Return to FreeSlabPool
   ```
   * 디스크 쓰기가 네트워크 수신보다 느려지면 `TCP Receivers`가 소켓 `read()`를 멈추고, OS 커널 TCP 수신 윈도우(Receive Window)가 자동으로 0으로 축소되어 송신 측 속도를 자연스럽게 조절한다.

---

## 5. 적응형 압축 엔진 명세 (i3-12100 최적화)

### 5.1 스레드 배분 전략 (Windows `tailscaled` 공존)
Intel Core i3-12100은 **4개의 P-코어(8논리 스레드)**를 보유한다. Windows 환경에서 `tailscaled.exe` (`wintun`)가 고속 암호화/패킷 처리에 약 $1.5 \sim 2$개 코어 분량의 연산을 소비하므로, TSFT 프로세스가 8스레드를 모두 점유하면 `tailscaled`가 기아 상태에 빠져 전체 처리량이 하락한다.

* **권장 워커 수:** Zstd 압축/해제 스레드 풀 **고정 4스레드**, Disk I/O 워커 **4스레드**(I/O 대기 위주), 네트워크 I/O **비동기 이벤트 루프 1~2스레드**.
* **컨텍스트 재사용:** 각 Zstd 워커 스레드는 `ZSTD_CCtx` / `ZSTD_DCtx` 인스턴스를 스레드 로컬(Thread-Local)로 영구 보유하여 매 블록마다 발생하는 해시 테이블 초기화 비용을 제거한다.

### 5.2 2단계 적응형 압축 우회 (Adaptive Bypass)

```text
[4 MiB 슬래브 입력]
       │
       ▼
  1단계: 슬래브 내 데이터가 100% 비압축 확장자 목록에 해당하는가?
  (.mp4, .mkv, .avi, .mov, .jpg, .jpeg, .webp, .heic, .png,
   .zip, .7z, .rar, .gz, .zst, .xz, .mp3, .flac, .aac, .woff2)
       ├── 예 ──────────────────────────────────────▶ [비압축 전송 (Flags=0x00)]
       ▼ 아니오
  2단계: 슬래브 앞부분 16 KiB 샘플을 Zstd Level 1로 테스트 압축
         압축 결과 크기 > 15.2 KiB (절감률 < 5%) 인가?
       ├── 예 ──────────────────────────────────────▶ [비압축 전송 (Flags=0x00)]
       ▼ 아니오
  3단계: 전체 4 MiB 슬래브를 설정 레벨(기본 Level 1, 저속 WAN 시 Level 3)로 압축
         최종 크기 >= RawLength * 0.96 이면 압축 결과 폐기 ──▶ [비압축 전송]
         그렇지 않으면 ──────────────────────────────▶ [압축 전송 (Flags=0x01)]
```

---

## 6. OS별 파일 시스템 및 디스크 I/O 명세

### 6.1 경로 정규화 및 보안 검증 (수신 측 필수)
Windows NAS가 수신한 `RelPath`는 디스크 접근 전 반드시 아래 규칙을 검증한다.
1. 절대 경로(`/`, `C:\`) 또는 상위 디렉터리 탈출(`..`) 포함 시 즉시 세션 거부.
2. Windows 금지 문자(`< > : " | ? *`) 및 예약 파일명(`CON`, `PRN`, `AUX`, `NUL`, `COM1`~`9`, `LPT1`~`9`) 거부.
3. 260자 경로 제한(`MAX_PATH`) 우회를 위해 모든 Win32 파일 API 호출 시 절대 경로 앞에 `\\?\` 접두사를 자동 부여한다.

### 6.2 Windows 최적화 (NAS 수신 및 Windows 송신)
* **송신 측 파일 열기:** `CreateFileW` 호출 시 `FILE_FLAG_SEQUENTIAL_SCAN`을 지정해 Windows 캐시 매니저의 공격적 Read-Ahead를 유도한다.
* **수신 측 공간 사전 할당 (NTFS 단편화 방지):**
  1. `REC_FILE_OPEN` 수신 시 임시 파일 `<TargetDir>\.<FileID>.tsft.part` 생성.
  2. 파일 크기가 $64\text{ KiB}$ 이상이면 `SetFileInformationByHandle`에 `FileEndOfFileInfo`를 전달해 즉시 파일 크기를 사전 예약하여 MFT 확장 락을 최소화한다.
* **디렉터리 생성 캐시:** 수신 측에 `HashSet<PathBuf>` 형태의 인메모리 디렉터리 캐시를 두어, 이미 생성 확인된 디렉터리에 대해 불필요한 `CreateDirectoryW` / `stat` 시스템 콜을 제거한다.
* **원자적 커밋 및 타임스탬프 복원:**
  1. 모든 청크 수신 완료 + 파일 전체 `xxHash3-64` 검증 일치 시에만 커밋 수행.
  2. `SetFileTime`으로 원본 `MtimeNs` 복원.
  3. `MoveFileExW(partPath, finalPath, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`로 원자적 교체 수행.

### 6.3 Linux 최적화 (Linux 클라이언트 송신)
* 파일 열기 시 `O_RDONLY | O_NOATIME` 시도 (소유권 불일치로 `EPERM` 반환 시 `O_RDONLY`로 폴백)하여 읽기 작업 중 디스크 메타데이터 쓰기(`atime` 갱신)를 방지한다.
* $64\text{ MiB}$ 이상의 대용량 파일은 읽기 전 `posix_fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL)`를 호출하고, 블록 읽기 완료 후 `POSIX_FADV_DONTNEED`를 호출해 OS 페이지 캐시 오염을 방지한다.

---

## 7. 장애 복구, 무결성 검증 및 이어받기 (Resume)

### 7.1 다중 스트림 Out-of-Order 대용량 파일 처리
대용량 파일(예: $10\text{ GiB}$)이 여러 `SOLID_BLOCK_FRAME`으로 나뉘어 4개 TCP 스트림에 분산 전송될 때, 수신 측은 파일별 상태 객체(`ActiveFileState`)를 관리한다.

* `ActiveFileState` 필드: `FileHandle`, `ExpectedSize`, `ReceivedBytes` (원자적 누적 카운터), `ExpectedXXH3`, `CommitReceived(bool)`.
* 각 청크는 `FileOffset`에 따라 즉시 병렬 기록(`pwrite` / `WriteFile` with `OVERLAPPED.Offset`)된다.
* `ReceivedBytes == ExpectedSize`이고 `CommitReceived == true`가 되는 시점에, 대용량 파일의 경우 디스크(또는 OS 페이지 캐시)에서 순차 `xxHash3` 검증을 수행하거나(인메모리 순서 해싱 불가 시), 소형/순차 파일은 메모리 쓰기 직전 스트리밍 해싱으로 즉시 검증 후 커밋한다.

### 7.2 전송 중 단일 TCP 스트림 끊김 복구
1. 송신 측은 전송 완료 후 아직 `BLOCK_ACK`를 받지 못한 블록의 **재구성 메타데이터(포함된 `FileID`, `Offset`, `Length` 목록)**만 경량 링 버퍼(최대 256개 블록 메타데이터, 수십 KB 수준)에 보관한다. (4 MiB 원본 데이터를 메모리에 붙잡고 있지 않음)
2. 특정 Data TCP 스트림이 끊기거나 `BLOCK_NACK`가 수신되면:
   * 송신 측은 새 Data TCP 연결을 맺고 동일 `SessionID`로 `DATA_BIND`를 재전송한다.
   * 미응답(Unacked) 블록을 메타데이터 기반으로 디스크에서 다시 읽어 `FLAG_RETRANSMIT` 플래그와 함께 재전송한다.

### 7.3 전체 세션 중단 후 재시작 (Resume 프로토콜)
* **소형 파일 ($< 16\text{ MiB}$):** 이미 최종 경로에 커밋된 파일 중 `FileSize`와 `MtimeNs`가 일치하면 `DIFF_RESPONSE`에서 `0=SKIP` 반환. 미완료 `.tsft.part` 파일은 삭제 후 처음부터 재전송.
* **대용량 파일 ($\ge 16\text{ MiB}$):** 수신 측은 연속으로 빈틈없이 기록된 안전 오프셋(High-Water Mark)을 $64\text{ MiB}$ 단위로 경량 체크포인트 파일(`.tsft.ckpt`)에 기록한다. 재접속 시 서버는 `2=RESUME`과 함께 마지막 검증된 체크포인트 오프셋을 반환하며, 송신 측은 해당 오프셋부터 `REC_FILE_CHUNK` 전송을 재개한다.

---

## 8. 기본 설정 파라미터 및 검증 벤치마크 기준

### 8.1 권장 기본 설정값 (`tsft.toml` 기준)

| 파라미터 | 기본값 | 설명 및 튜닝 가이드 |
| :--- | :---: | :--- |
| `slab_size_mib` | `4` | 파편화 파일 패킹 단위. RAM이 넉넉하고 1Gbps 이상이면 `8` 고려 |
| `data_streams` | `4` | 동시 평문 TCP 스트림 수. RTT $> 50\text{ ms}$이면 `6~8`로 상향 |
| `socket_buf_mib` | `8` | TCP `SO_SNDBUF` / `SO_RCVBUF` 크기 |
| `zstd_level` | `1` | i3-12100 최적값. WAN이 $200\text{ Mbps}$ 이하이면 `3`으로 상향 |
| `zstd_workers` | `4` | `tailscaled` CPU 여유 확보를 위해 논리 코어 수의 50% 유지 |
| `max_pool_slabs_tx` | `64` | 송신 최대 버퍼 메모리 ($256\text{ MiB}$) |
| `max_pool_slabs_rx` | `96` | 수신 최대 버퍼 메모리 ($384\text{ MiB}$) |

### 8.2 실시간 텔레메트리 (구현 필수 출력 지표)
병목 지점을 즉시 파악할 수 있도록 송/수신 CLI는 1초 주기로 아래 5개 지표를 출력한다.
1. **Goodput (유효 처리량, MB/s):** 압축 전 원본 파일 기준 전송 속도 (압축 이득으로 물리 회선 속도 초과 가능).
2. **Wire Rate (회선 전송량, Mbps):** 실제 Tailscale 터널로 나가는 물리 대역폭 점유율.
3. **Comp Ratio (평균 압축률, %):** $\left(1 - \frac{\text{WireBytes}}{\text{RawBytes}}\right) \times 100$.
4. **Bypass Ratio (%):** 적응형 우회로 압축을 건너뛴 블록 비율.
5. **Pool Saturation (%):** 슬래브 풀 사용률 (송신 측 100% 지속 시 네트워크 병목, 0% 근접 시 디스크 읽기/압축 병목).

### 8.3 구현 검증을 위한 3대 테스트 시나리오
구현 완료 후 기존 Windows SMB 대비 아래 3가지 데이터셋으로 성능과 안정성을 검증한다.

1. **극단적 파편화 테스트:** $4\text{ KiB}$ 텍스트/소스 파일 $50,000$개 (총 약 $200\text{ MiB}$).
   * *합격 기준:* SMB 대비 10배 이상 속도 향상, 압축률 $60\%$ 이상, NAS 메모리 사용량 $512\text{ MiB}$ 미만 유지.
2. **대용량 비압축성 테스트:** $10\text{ GiB}$ 단일 `.mp4` 또는 랜덤 바이트 파일.
   * *합격 기준:* 적응형 우회율 $99\%$ 이상, `iperf3`로 측정한 Tailscale 단일/다중 TCP 최대 대역폭의 $90\%$ 이상 도달.
3. **강제 장애 복구 테스트:** $10\text{ GiB}$ 혼합 데이터셋 전송 중 50% 시점에서 프로세스 강제 종료(`SIGKILL`) 및 재실행.
   * *합격 기준:* 기전송 완료 파일 전량 `SKIP`, 대용량 파일 `RESUME` 정상 동작, 최종 수신 디렉터리 전체 `xxHash3` 원본과 $100\%$ 일치.