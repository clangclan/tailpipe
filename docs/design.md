# Tailpipe 구현 설계 (v0.4)

원본 명세: [`tailscale.md`](../tailscale.md) (TSFT v1.0). 이 문서는 명세를 Rust로 구현하면서 **결정한 사항과 명세에서 달라진 점**만 기록한다. 제품 이름은 Tailpipe이고, 전송 프로토콜 이름(TSFT)과 임시 파일 이름(`.tsft.part`/`.tsft.ckpt`)은 그대로 둔다. GUI 설계: [`superpowers/specs/2026-12-04-tailpipe-gui-design.md`](superpowers/specs/2026-12-04-tailpipe-gui-design.md)

## 1. 사용자 결정 사항 (2026-12-04)

| 항목 | 결정 |
| :--- | :--- |
| 구현 언어 | Rust. 창 프로그램 `tailpipe.exe`(egui)와 명령줄 `tailpipe-cli.exe` |
| 전송 방향 | **양방향.** 공유하는 PC가 서버(서비스)를 돌리고, 어느 쪽에서든 `push`(업로드) / `pull`(다운로드) |
| 저장 위치 | 지금은 서버 설정의 **폴더 하나(root)**. 나중에 여러 공유나 상대 PC 전체 경로 접근으로 넓힐 수 있게 HELLO에 `Namespace` 필드를 둔다 |
| 서버 실행 형태 | **Windows 서비스** `tailpipe` (설치 화면에서 공유를 켜면 설치). 콘솔 실행(`tailpipe-cli serve`)도 지원 |
| 설치 | exe 하나가 스스로 설치한다(UAC 한 번). 레포 이름 `tailpipe` |
| 같은 이름 파일 | 내용이 다를 수 있는 기존 파일은 **전송 전에 물어본다** |
| 화면 배치 | **나란히**(내 PC / 상대 공유 폴더)와 **탐색기**(기기 / 폴더 / 내용) 둘 다 |
| 형상 관리 | GitHub 공개 레포 `clangclan/tailpipe` (AGPL-3.0-only). 빌드한 exe는 작업 폴더에 둔다 |

## 2. 역할 모델

- **제어 연결과 데이터 연결은 항상 클라이언트가 건다** (서버는 Tailscale IP에서만 listen).
- 데이터가 흐르는 방향은 `Op`로 정한다.
  - `PUSH`: 클라이언트 = **Sender**, 서버 = **Receiver**
  - `PULL`: 서버 = **Sender**, 클라이언트 = **Receiver**
- 명세의 방향 표기(C→S / S→C)는 "Sender→Receiver"로 일반화한다.
  - `MANIFEST_BATCH`, `SESSION_FINISH`(먼저 보냄): Sender → Receiver
  - `DIFF_RESPONSE`, `BLOCK_ACK`/`NACK`, `FILE_RESULT`: Receiver → Sender
- 포트는 하나(기본 `47800`)만 쓴다. 첫 바이트로 연결 종류를 구분한다(`0x01`=HELLO 제어 연결, `'T'`=`DATA_BIND` 데이터 연결).

## 3. 명세 대비 변경/확장 사항

| # | 위치 | 변경 | 이유 |
| :-: | :--- | :--- | :--- |
| 1 | `HELLO` | 뒤에 확장 필드 `Op(1B)` `NsLen(2B)` `Namespace` `PathLen(2B)` `Path` 추가 | 양방향 전송과 저장 위치 지정. 지금 Namespace는 `""`(기본 root)만 받는다 |
| 2 | `HELLO_ACK` | 뒤에 `MsgLen(2B)` `Message` 추가 | 거부 사유를 클라이언트에 보여 주기 위해 |
| 3 | 새 메시지 `0x0B FILE_RESULT` | `FileID(4B)` `Status(1B)` `MsgLen(2B)` `Msg` (Receiver → Sender) | 파일 단위 실패(해시 불일치, 잘못된 이름, I/O 오류)를 Sender에 알린다 |
| 4 | 새 레코드 `0x05 REC_FILE_ABORT` | 읽기 도중 원본 파일이 사라지거나 잠기면 Receiver에 `.part` 폐기를 지시 | 명세에 원본 읽기 실패 처리가 없어서 |
| 5 | `.part`/`.ckpt` 이름 | `.<xxh3_64(RelPath) 16자리><xxh3_64(Size‖MtimeNs) 16자리>.tsft.part` (`.tsft.ckpt`, 체크포인트 임시 파일 `.tsft.ckpt.tmp`). 소문자 16진수 32자리 | 명세의 `.<FileID>`는 세션마다 바뀌어 이어받기 때 이전 파일을 찾지 못한다. 원본(크기·mtime)이 다른 같은 이름 파일은 이어받기 상태를 같이 쓰지 않는다. 큰 파일을 처음부터 다시 받을 때는 그 원본의 `.ckpt`를 지우고(`.part`는 잘라서 다시 쓴다), 같은 이름의 다른 원본이 남긴 임시 파일은 24시간 넘게 바뀌지 않은 것만 지운다(다른 기기의 이어받기 상태를 지키기 위해) |
| 6 | 중복 블록 | Receiver가 처리 끝난 `BlockSeqID`를 기억해 두고, 같은 블록이 다시 오면 쓰지 않고 ACK만 다시 보낸다 | 스트림 재연결 뒤 재전송된 블록이 `ReceivedBytes`에 두 번 더해지는 것을 막는다 |
| 7 | 파일 상태 생성 | 매니페스트에서 미리 만든다. 레코드는 어떤 순서로 와도 된다 | 대용량 파일의 CHUNK가 다른 스트림의 OPEN보다 먼저 올 수 있다 |
| 8 | 전체 파일 해시 검증 | 순서대로 도착한 청크는 메모리에서 바로 해싱한다. 순서가 어긋난 구간은 빈틈이 메워질 때 디스크(페이지 캐시)에서 다시 읽어 해싱한다 | 10 GiB 파일을 마지막에 통째로 다시 읽지 않기 위해 |
| 9 | Heartbeat 타임아웃 | 1초마다 보내고, 기본 **10초**(설정 가능) 동안 아무것도 안 오면 끊긴 것으로 본다 | 데이터 스트림 4개가 병목 버퍼를 채우면 제어 메시지가 몇 초씩 늦을 수 있다 |
| 10 | 경로 검증 | 절대 경로나 `..`가 있으면 **세션 거부**. Windows 금지 문자, 예약 이름, 끝의 `.`/공백, 대소문자만 다른 중복 이름은 **해당 파일만 건너뛴다**(`FILE_RESULT`) | Linux에서 보낸 `a:b` 같은 파일 하나 때문에 전체 전송이 실패하지 않게 |
| 11 | mtime 비교 | 1 µs 차이까지(설정 `mtime_tolerance_ms`로 더 넓힐 수 있음) 같은 것으로 본다 | NTFS는 100 ns 단위라서, Linux의 ns 단위 mtime과 정확히 같지 않다 |
| 12 | 클라이언트 목적지 검증 | 연결할 IP가 Tailscale 대역이 아니면 연결을 거부한다 | 평문 프로토콜이 인터넷으로 나가는 것을 막는다 |
| 13 | 데이터 연결 검증 | `DATA_BIND`를 보낸 IP가 제어 연결의 IP와 같아야 한다 | SessionID 유출을 막는 추가 방어 |
| 14 | 송신 측 ACK 대기 윈도 | ACK를 못 받은 블록은 최대 256개. 더 쌓이면 Reader가 기다린다(그동안에도 재전송 요청은 처리) | 명세 7.2의 링 버퍼 크기를 그대로 흐름 제어에 쓴다 |
| 15 | 세션 오류 통지 | `FILE_RESULT`의 FileID가 `0xFFFFFFFF`이면 세션 전체가 실패했다는 뜻이다(메시지에 사유) | 상대가 왜 끊었는지 양쪽 로그에 남기기 위해 |
| 16 | 겹치는 세션 | 서버는 한쪽이라도 PUSH인 두 세션의 대상 폴더가 겹치면(같거나 상위/하위) 나중 세션을 `BUSY`로 거부한다. PULL끼리는 겹쳐도 된다. Windows에서는 아직 없는 PUSH 대상(`Photos`/`photos`)도 대소문자를 무시하고 비교한다 | 같은 `.part`를 두 세션이 동시에 쓰는 것을 막는다 |
| 17 | 임시 파일 제외 | 16자리 또는 32자리 소문자 16진수 이름 뒤에 `.tsft.part`, `.tsft.ckpt`, `.tsft.ckpt.tmp`가 붙은 파일과 16자리 `.tsft.lock`을 전송 목록에서 제외한다. 수신 측도 이 이름을 예약하며 Windows에서는 대소문자 별칭까지 검사한다. | `.notes.tsft.ckpt.manual.txt`처럼 일부 문자열만 일치하는 사용자 파일은 전송한다. |
| 18 | 새 Op `3 LIST` | HELLO의 `Op=3`, `Path` = 볼 폴더. 서버는 인증 뒤 `HELLO_ACK`, 바로 아래 항목들의 `MANIFEST_BATCH`(폴더 먼저, 이름순; 링크·정션·`.tsft` 임시 파일 제외)를 보내고 연결을 닫는다. 세션 자리와 데이터 연결을 쓰지 않는다. 한 번에 최대 100,000개이고, 잘렸으면 마지막 배치 앞에 `FILE_RESULT(FileID=0xFFFFFFFF, Status=OK, "truncated:<전체 개수>")`를 보낸다. `allow_push`와 `allow_pull`이 둘 다 꺼져 있으면 `DENIED` | GUI가 상대 공유 폴더를 한 단계씩 펼쳐 보기 위해 |
| 19 | 같은 이름 파일 묻기 | HELLO의 `client_flags` 비트 `0x1`(`ASK_CONFLICTS`)을 켠 PUSH에서, Receiver는 크기나 mtime이 다른 기존 파일을 `DIFF_RESPONSE`의 `Action=3 CONFLICT`로 표시하고, 이어서 `0x0C CONFLICTS`(`Count(4B)` + 항목마다 `FileID(4B)` `Size(8B)` `MtimeNs(8B)`: 받는 쪽 기존 파일)를 보낸다. Sender는 `0x0D RESOLVE`(`Count(4B)` + 덮어쓸 `FileID(4B)`들)로 답하고, 나머지는 건너뛴 것으로 처리된다. 플래그가 없으면 예전처럼 덮어쓴다. PULL에서는 클라이언트가 로컬에서 묻기 직전에 `0x0E CONFLICT_PENDING`(빈 payload)을 보내고, 결정 뒤 `DIFF_RESPONSE`를 보낸다 | 사용자 결정: 덮어쓰기 전에 물어보기. 클라이언트가 ASK_CONFLICTS 플래그로 요청한다 |
| 20 | 서버 식별 | 성공한 `HELLO_ACK`의 `Message`에 `tailpipe/<버전>`을 넣는다 | 기기 목록에서 "Tailpipe 있음/없음"과 버전 차이를 보여 주기 위해 |
| 21 | 상호 인증 | `AUTH_RESPONSE`는 `ClientNonce(32B)` `HMAC(32B)`(64B)이고, HMAC = `HMAC-SHA256(PSK, "TSFT-v2 client auth\0" ‖ ServerNonce ‖ ClientNonce)`. 성공한 `HELLO_ACK`(세션과 LIST 모두)는 `Message` 뒤에 `Proof(32B)` = `HMAC-SHA256(PSK, "TSFT-v2 server proof\0" ‖ ServerNonce ‖ ClientNonce ‖ HELLO_ACK의 Status~Message 바이트)`를 붙인다. 클라이언트는 증명이 없거나 틀리면(챌린지 없이 온 OK 포함) 매니페스트·데이터를 하나도 보내지 않고 연결을 끊는다(`client::ServerUnverified`). 거부 응답에는 증명이 없다 | 명세는 서버가 PSK를 안다는 것을 확인하지 않아서, OK만 돌려주는 가짜 서버가 PUSH 파일을 받거나 가짜 PULL 데이터를 줄 수 있었다. 방향마다 다른 도메인 문자열이라 한쪽 답을 다른 쪽에 재사용할 수 없다. 현재 와이어 버전은 TSFT v2다. 다른 버전의 HELLO에는 인증 전에 VERSION_MISMATCH로 응답한다 |
| 22 | 인증 전 제한 | 인증 전에는 제어 메시지 payload 64 KiB까지만 받고 zstd 플래그는 거부한다(양쪽 모두). 서버는 인증 전 연결(HELLO 단계, `DATA_BIND`)을 동시에 128개, 한 주소에서는 32개까지만 두고 넘치면 바로 RST로 끊는다. `DATA_BIND`의 스트림 번호가 세션의 스트림 수 이상이면 RST | 인증 전 자원을 제한하고, 한 주소의 8스트림 세션 두 개와 목록 조회·프로브가 겹칠 여유를 둔다 |
| 23 | PUSH 대상 확인 순서 | 서버는 시작할 때 공유 폴더를 열어 두고, 세션 수와 대상 충돌을 확인한 뒤 그 폴더를 기준으로 수신 디렉터리를 연다. PUSH 시작 경로와 개별 수신 항목 모두 중간 정션·심볼릭 링크를 거부한다. | 거부된 세션이 폴더를 만들거나 수신 파일이 공유 폴더 밖에 저장되는 일을 막는다. |
| 24 | 서버 주소 | `server.bind`가 비어 있으면 Tailscale 대역 주소 중 Tailscale 어댑터(Windows: 이름에 "Tailscale", 그 밖: `tailscale*`/`utun*`)의 주소에서만 listen한다. 어댑터를 찾지 못하면 예전처럼 대역의 모든 주소에서 listen하고 경고를 남긴다 | 통신사 CGNAT도 100.64.0.0/10을 쓰기 때문 |
| 25 | 읽지 못한 폴더 | Sender가 목록을 만들다 하위 폴더를 읽지 못하면(일부만 읽힌 경우 포함) 마지막 `MANIFEST_BATCH` 바로 뒤에 그 폴더의 FileID로 `FILE_RESULT(Status=IO_ERROR, "cannot list folder: <사유>")`를 **Sender → Receiver** 방향으로 보낸다. Receiver는 그 항목을 실패로 기록하고 답하지 않는다. 그 폴더는 만들지 않는다. 최상위 폴더 자체를 읽지 못하면 세션을 시작하지 않는다 | 읽지 못한 폴더가 빈 폴더 + "0 failed"로 끝나지 않게(양쪽 요약에 실패로, CLI 종료 코드 2) |
| 26 | 원본 변경 감지 | Sender는 원본을 연 직후와 마지막으로 읽은 뒤 크기·mtime을 매니페스트와 비교해, 다르면 `REC_FILE_ABORT("changed during transfer …")`를 보낸다. 자동 재시도는 하지 않는다 | 대기 중에 바뀐 파일이 잘린 채로 커밋되지 않게. 다시 보내면 새 크기로 전송된다 |
| 27 | 같은 목적지 동시 쓰기 | GUI와 CLI가 목적지별 운영체제 파일 잠금을 공유한다. 수신 계획 뒤 목적지 파일이 생기거나 교체되면 해당 항목을 실패 처리한다. 처음에 비어 있던 목적지는 기존 파일을 교체할 수 없는 방식으로 저장한다. | 충돌 응답을 기다리는 동안 다른 전송이 저장한 파일을 보존한다. |
| 28 | 새 Op `4 BENCH` (0.4.0) | HELLO의 `Path` = `"upload"`/`"download"`(클라이언트 기준). 인증·세션 자리·`DATA_BIND`는 PUSH와 같고, 데이터 연결에는 버릴 난수 바이트가 흐른다. 서버는 250 ms마다 `0x0F BENCH_REPORT`(`ElapsedMs(4B)` `Bytes(8B)`, 받거나 쓴 누적 바이트)를 보내고, `SESSION_FINISH`·오류·10초 중 먼저 오는 때 끝낸다. 공유가 모두 꺼져 있으면 `DENIED`, 다른 Path는 `BAD_PATH`. 0.3.x 서버는 모르는 Op로 거부한다 | 자동 조정의 대역폭 측정. 사용자 결정: 버튼(`tailpipe-cli bench`, 설정의 **측정**)을 누를 때만 잰다 |
| 29 | `client_flags` 비트 `0x2` `ADAPTIVE_ZSTD` (0.4.0) | 보내는 쪽이 zstd 수준을 HELLO의 수준에서 시작해 1·3·6·9 사이에서 옮긴다(PUSH 상한 9, PULL은 서버의 `max_zstd_level`). 옛 서버는 비트를 무시하고 요청 수준을 고정으로 쓴다 | 데이터·링크·CPU에 따라 병목이 다르다 |
| 30 | 데이터 연결 입출력 | 블록 payload를 256 KiB 단위로 쓰고 읽으며 그때마다 바이트를 집계하고, 250 ms마다 OS의 TCP 정보(`SIO_TCP_INFO`/`TCP_INFO`: RTT, 보낸·받은·재전송 바이트)를 스트림별로 기록한다 | 속도 표시가 블록 단위 계단이 되지 않게. 전송 현황 창의 네트워크 바이트·RTT·재전송 |
| 31 | 멈춤 판단 | 보내는 쪽은 60초 동안 ACK도 없고 데이터 연결에 쓴 바이트도 없을 때만 재전송하고 다시 연결한다 | 큰 블록 + 느린 링크에서 정상 전송을 끊던 문제 |
| 32 | `client_flags` 비트 `0x4` `DIR_SIZES`, 메시지 `0x10 DIR_SIZE` (0.4.1) | `Op=3 LIST`와 함께 쓴다. 서버는 마지막 `MANIFEST_BATCH` 뒤 같은 연결에서 목록에 든 폴더마다(목록 순서, 잘린 목록이면 보낸 것만) 그 아래 전부(모든 단계, 링크·정션·`.tsft` 임시 파일 제외)를 세어 `DIR_SIZE`(`FileID(4B)` `Bytes(8B)` `Files(8B)` `Flags(1B)` = 21B; FileID = 목록의 FileID; Flags 비트 0 = done, 비트 1 = partial, 그 밖의 비트가 서 있으면 잘못된 메시지)를 보낸다. 약 250 ms마다 done 없이, 끝나면 done 하나(첫 조각에 끝난 폴더는 done만). 그 폴더나 그 아래 어느 폴더를 열거나 읽을 수 없으면 partial(합계는 하한)이고, 목록 뒤 사라진 폴더는 0 B·done·partial이다. 서버 전체에서 동시에 최대 2개 조각만 걷는다: 한 연결은 조각(약 250 ms) 하나마다 자리를 돌려주고 줄 맨 뒤에 다시 서며, 자리는 가장 오래 기다린 연결부터 받는다(큰 폴더 둘이 걷는 중에도 작은 폴더는 금방 끝난다). 전송 세션이 하나라도 돌고 있으면 새 조각을 시작하지 않는다. 걷는 스레드는 백그라운드 모드(Windows `THREAD_MODE_BACKGROUND_BEGIN`, 낮은 CPU·I/O 우선순위)다. 자리나 전송 끝을 기다리는 연결은 1초 이내마다 `HEARTBEAT`를 보낸다. 조각 사이에는 디렉터리 핸들을 열어 두지 않는다(걷는 폴더나 그 위 폴더의 이름을 바꿀 수 있게). 쓰기 실패(클라이언트가 떠남)나 서버 종료 때 바로 멈추고, 이 단계의 쓰기 시간 제한은 30초다. 다 보내면 연결을 닫는다. 세션 자리와 업데이트의 유휴 판단에는 영향이 없다. 클라이언트(`client::list_sized`)는 30초 동안 아무것도 오지 않거나 다른 메시지가 오면 끝낸다. 옛 서버는 비트를 무시하고 목록 뒤 바로 닫는다 | GUI가 목록이 뜨자마자 폴더 크기를 보여 주기 위해. 연결을 새로 열지 않고, 여러 목록이 서버 디스크를 한꺼번에 훑지 않게 |

## 4. 스레드 파이프라인

```text
Sender:   Planner ─units─▶ Reader×2 ─(16)─▶ Zstd×4 ─(16)─▶ StreamSender×N ─▶ 슬래브 반환
             ▲ 재전송 요청(NACK, 스트림 재연결)         └─ BLOCK_ACK로 윈도 토큰 반환
Receiver: StreamReader(연결마다 1개) ─(24)─▶ Verify+Zstd×4 ─(32)─▶ DiskWriter×4 ─▶ ACK, 슬래브 반환
Control:  Reader 스레드(heartbeat 감시) + Writer 스레드(ACK 묶어 보내기, 1초 heartbeat)
```

- 슬래브 풀: 크기가 `compress_bound(slab)`인 버퍼를 미리 할당해 bounded 채널로 돌려 쓴다. 압축/해제 결과는 워커가 가진 버퍼와 **swap**하므로 메모리를 더 쓰지 않고 복사도 없다.
- Unit 구성: 슬래브보다 작은 파일은 (디렉터리, 확장자, 이름) 순으로 정렬해 약 4슬래브 분량씩 묶는다. 슬래브 이상인 파일은 파일 하나가 Unit 하나다. 한 Unit은 Reader 하나가 순서대로 읽으므로 파일 해시를 스트리밍으로 계산할 수 있다.
- 중단(abort): 공용 `Abort` 신호가 채널 대기를 깨우고 등록된 소켓을 `shutdown`해서 블로킹된 스레드를 모두 풀어 준다.
- 자동 조정(`transfer.auto`, 기본 켬, `src/tune.rs`): 클라이언트가 그 기기의 저장된 측정(`%LOCALAPPDATA%\Tailpipe\tuning.json`)과 CPU 측정으로 슬랩 크기·스트림 수·소켓 버퍼·슬랩 수(메모리 예산 `memory_budget_mib` 안)·zstd 시작 수준과 작업자 수를 정해 HELLO로 제안한다. 측정이 없으면 기본값을 쓴다. 규칙은 [`superpowers/specs/2026-12-04-auto-tune-design.md`](superpowers/specs/2026-12-04-auto-tune-design.md) §4.
- 적응형 zstd(#29): 조정기가 100 ms마다 압축 대기 큐와 전송 대기 큐가 찬 정도를 재고 2초마다 판단한다. 전송 대기가 75% 이상 찼고 압축한 블록이 있으면 한 단계 올리고, 전송 대기가 25% 이하이고 압축 대기가 75% 이상이면 한 단계 내린다.

- 서버는 PUSH의 `CONFLICTS` 전송 또는 PULL의 `CONFLICT_PENDING` 수신 뒤 5분 안에 결정을 받지 못하면 세션을 종료하고 슬롯을 해제한다. 파일 목록 준비나 데이터 전송 중에는 이 제한을 적용하지 않는다.
- 서버 종료 시 로컬 알림으로 리스너의 연결 대기를 깨우고 accept 스레드가 끝날 때까지 기다린다.

## 5. 이어받기(Resume)

- 16 MiB 이상인 파일: 연속으로 기록된 끝 위치(HWM)가 마지막 체크포인트보다 64 MiB 이상 앞서면 `sync_data` 후 `.ckpt`를 원자적으로 갱신한다(임시 파일에 쓰고 이름 바꾸기).
- 재접속하면 Receiver는 `.ckpt`의 size/mtime이 매니페스트와 맞는지 확인한다. 맞으면 `.part`의 `[0, HWM)`을 읽어 해시 상태를 복원하고 `RESUME(HWM)`을 응답한다. Sender도 앞부분을 읽어 해시만 계산한 뒤 HWM부터 보낸다.
- HWM이 파일 크기와 같으면(이름 바꾸기 직전에 죽은 경우) OPEN과 COMMIT만 보내 커밋을 마친다.

## 6. CLI

```text
tailpipe-cli init [--root DIR] [--force]   # tailpipe.toml 생성 (새 PSK 포함)
tailpipe-cli keygen                        # PSK만 출력
tailpipe-cli serve                         # 콘솔 서버
tailpipe-cli service install|uninstall|start|stop|status   # Windows 서비스 (방화벽 규칙 포함)
tailpipe-cli push <LOCAL> <HOST>:[REMOTE_DIR]   [--on-conflict ask|overwrite|skip]
tailpipe-cli pull <HOST>:<REMOTE_PATH> <LOCAL_DIR>   [--on-conflict ...]
tailpipe-cli addrs                         # 감지된 Tailscale 주소
tailpipe-cli bench <HOST>                  # 대역폭(Op 4)·CPU 측정을 저장하고 고를 값을 출력
```

- 원본 경로가 `/` 또는 `\`로 끝나면 폴더 안의 내용만 보낸다(rsync 방식). 아니면 폴더 이름까지 포함해서 보낸다.
- `--on-conflict ask`(기본값)는 터미널에서 묻는다. 터미널이 아니면 목록만 출력하고 전송하지 않는다.
- 설정 파일은 `--config` → 환경 변수 `TAILPIPE_CONFIG` → exe와 같은 폴더의 `tailpipe.toml` → `%ProgramData%\Tailpipe\tailpipe.toml`(Unix: `~/.config/tailpipe/tailpipe.toml`) 순서로 찾는다.

## 6-1. 창 프로그램과 설치

- `tailpipe.exe`를 실행하면 시작 방식을 정한다: `--config`/`TAILPIPE_CONFIG` → 그 설정으로 실행, exe 옆에 `tailpipe.toml` → 설치 없이 실행, 설치 안 됨 → 설치 화면, 설치된 exe 자신 → 실행, 설치된 것보다 새 버전 → 업데이트 화면, 같거나 오래된 버전 → 설치된 exe를 실행하고 끝낸다.
- 설치는 `tailpipe.exe admin install --plan <json>`을 UAC로 다시 실행해서 한다. 결과는 `<plan>.result.json`(`ok`, `error`, `notes`)으로 돌려받는다. 설정 적용(`admin apply-config`)과 제거(`admin uninstall`, Windows 설정 → 앱의 제거 명령)도 같은 방식이다.
- 설치 위치: `%ProgramFiles%\Tailpipe\{tailpipe,tailpipe-cli}.exe`, 설정과 로그 `%ProgramData%\Tailpipe\`, 서비스 `tailpipe`, 방화벽 규칙 `Tailpipe`, 시작 메뉴와 (선택) 공용 바탕 화면 바로 가기, `HKLM\...\Uninstall\Tailpipe`.
- `%ProgramData%\Tailpipe`와 서비스 설정 파일은 Administrators와 SYSTEM이 수정할 수 있고 일반 사용자는 읽을 수 있다. 설치·업데이트는 설정과 로그를 열어 링크 수, 소유자와 파일 자체의 DACL을 검사하고 검증된 핸들로 권한을 복구한다. 안전하게 보존할 수 없는 설치 파일은 제거하거나 별도 이름으로 옮긴다. 데이터 폴더 전체를 옮겨야 할 때는 기존·신규 공유 경로와 그 경로의 별칭을 먼저 검사하고, 공유 데이터를 옮기게 되면 설치를 중단한다.
- 예전 `tsft` 서비스가 있으면 그 설정에서 키와 폴더를 가져오고, 설치할 때 예전 서비스와 `TSFT` 방화벽 규칙을 지운다. 예전 파일은 지우지 않는다.
- 업데이트(`src/update.rs`, `src/gui/updater.rs`):
  - 설치된 exe로 실행 중인 창만 확인한다. 시작하고 5초 뒤와 6시간마다 확인한다.
  - GitHub 릴리스의 `latest/download/tailpipe-update.json`과 그 버전의 `.sig`를 받는다. API는 쓰지 않는다.
  - 서명은 Ed25519로, `"Tailpipe update v1\0"` + json 바이트에 대해 확인한다. 공개 키는 `update::RELEASE_KEY`이다.
  - 서명이 맞고 더 새 버전이면 상단 바에 업데이트 버튼을 띄운다.
  - 버튼을 누르면 릴리스를 `%LOCALAPPDATA%\Tailpipe\update-requests\request-<임의>\release\`에 받아 크기와 SHA-256을 확인한다. 그다음 설치된 `tailpipe.exe admin update --staging <폴더>`를 UAC 한 번으로 실행한다. 이 프로세스는 설치 잠금을 잡고 서명을 다시 검증해 두 exe를 `%ProgramFiles%\Tailpipe\.tailpipe-update-<임의>\`(관리자·SYSTEM만 쓰기)로 복사한 뒤, 그 안의 새 `tailpipe.exe admin install-staged --stage <폴더>`를 실행해 결과(`install.result.json`)를 전한다. 설치 단계는 새 exe가 하므로 새 버전이 설치 단계를 바꿀 수 있다. `install-staged`는 이후 모든 버전이 유지한다. 끝나면 설치된 새 exe를 띄우고 창을 닫는다.
  - 공유 서비스는 쓰는 PC가 없을 때만 멈춘다: 사용자 제어 `STOP_IF_IDLE`, 이것을 모르는 0.4.0 이하 서비스는 서비스 프로세스의 ESTABLISHED TCP 연결이 없을 때 보통 중지. 쓰는 중이면 업데이트하지 않는다. 중지한 뒤 실패하면 옛 exe(`.old`)와 옛 서비스로 되돌리고, 설치된 앱 목록의 버전은 마지막에 써서 다시 시도할 수 있다.
  - 0.3.0은 `admin install --plan`을 받은 새 exe로 실행했고 `%LOCALAPPDATA%\Tailpipe\update\<버전>\`에 받았다. 그 경로도 같은 업데이트 단계를 거친다. 옛 받은 폴더는 창이 시작할 때 지운다.
  - 릴리스는 서명 키가 있는 PC에서 `tools/release.ps1`로 만든다. 키를 GitHub에 두지 않는다.
- 전송 현황 창(`src/gui/status_window.rs`, `history.rs`): 상단 바 버튼으로 여는 별도 OS 창. 1초마다 진행 중인 작업의 누적 값 차이를 더해 최근 5분을 그린다. 네트워크 = 보내는 쪽 TCP 보낸 바이트(받는 쪽은 받은 바이트, TCP 정보가 없으면 소켓에 쓴·읽은 바이트), 실질 = 받는 쪽이 반영한 파일 바이트.
- 설정의 자동 조정 영역: 기기마다 측정 결과와 **측정** 버튼(`src/gui/measure.rs`, 전송 중에는 꺼짐).
- 전송 대기열은 기기마다 작업 하나씩 차례로 돌린다. 같은 이름 파일 묻기(#19)는 대기열이 창에 대화 상자를 띄우고 사용자의 답을 기다린다.

## 7. 테스트

- `cargo test`: 단위 테스트와 `tests/e2e.rs`(같은 프로세스에서 127.0.0.1 서버 + 클라이언트, `dev.allow_loopback`).
  - push → 다시 push(전부 건너뜀) → 바뀐 파일만 전송 → pull 왕복, 파일/폴더 단위 push·pull, 빈 파일·빈 폴더·한글 이름
  - 잘못된 경로(`..`), 없는 경로, 틀린 PSK 거부
  - 데이터 스트림 0을 강제로 끊은 뒤 재연결·재전송 (push: 클라이언트 쪽, pull: 서버 쪽)
  - PUSH·PULL을 ACK 뒤 중단한 다음 다시 시작해 체크포인트 이후만 전송하는지 확인
  - 내부 체크섬 오류를 주입해 BLOCK_NACK 뒤 블록을 재전송하고, 오류가 계속되면 재시도 한도에서 실패하는지 확인
  - LIST(잘린 목록 포함), 같은 이름 파일 묻기(push·pull, 덮어쓰기·건너뛰기·취소), 전송 중 취소
- `tests/gui_queue.rs`: 창 없이 전송 대기열을 실제 서버와 돌린다(순서, 취소, 연결 실패, 종료 시 정리).
- `tests/gui_snapshots.rs`: 가짜 PC·공유·기기로 창을 그려 `tests/snapshots/*.png`와 비교한다(나란히, 탐색기, 어두운 테마, 대기열, 같은 이름 대화 상자, 설정, 설치, 업데이트). 설치 화면의 체크 상자와 스위치가 접근성 이름을 갖는지도 본다.
- 설치(UAC, 서비스, HKLM, 방화벽, 바로 가기)는 가짜 시스템(`install::System`)으로 단위 테스트하고, 실제 설치는 사람이 한 번 확인한다.
- 숨겨진 테스트 옵션: `push/pull --debug-drop-stream-after N`, `--debug-abort-after-acks N`.
- 참고 수치(이 PC 루프백, 릴리스 빌드, 기본 설정): 1 GiB(난수 512 MiB + 로그 텍스트 512 MiB) push 약 919 MB/s, pull 약 897 MB/s. 0.4.0 자동 조정(측정 없음): push 약 916 MB/s, pull 약 926 MB/s.
- `tests/e2e_bench.rs`: BENCH 올리기·내리기 측정, 세션 자리 반환, 거부·BUSY, 취소. 자동 조정은 `tests/e2e.rs`의 저장된 측정 사용·수동 모드 테스트.
- `tests/e2e_sizes.rs`: 목록 뒤 폴더 크기(최종·진행 중 크기, 잘린 목록, 그냥 LIST는 바로 끝남, 옛 서버, 엉뚱한 메시지, 끊긴 연결이 자리를 돌려줌, 큰 폴더 둘 뒤의 작은 폴더가 금방 끝남, 읽을 수 없는 폴더는 partial, 서버 종료; 전송 중 멈춤은 `server.rs` 단위 테스트). 숨겨진 테스트 옵션 `dev.dir_size_slow_ms`로 조각마다 쉬게 한다.

## 8. 아직 구현하지 않은 것

- 여러 공유 / 상대 PC 전체 경로 접근 (`Namespace` 자리만 마련해 둠)
- 서버 세션 여러 개가 슬래브 메모리 예산을 함께 나눠 쓰기 (지금은 `max_sessions`로 개수만 제한)
- Linux용 서비스 파일 (systemd unit)
- 공유 폴더 아래 링크·정션은 전송 목록에서 제외한다. PUSH에서 수신 경로에 링크·정션이 있으면 해당 경로로 저장할 수 없다(#23).
