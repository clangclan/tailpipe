<p align="center">
  <img src="assets/tailpipe-256.png" width="112" alt="Tailpipe 아이콘">
</p>

<h1 align="center">Tailpipe</h1>

<p align="center">
  Windows와 Mac에서 Tailscale로 대용량 파일을 빠르게 주고받습니다.
</p>

<p align="center">
  <a href="https://github.com/clangclan/tailpipe/releases/latest"><img src="https://img.shields.io/github/v/release/clangclan/tailpipe?label=release" alt="최신 릴리스"></a>
  <a href="https://github.com/clangclan/tailpipe/actions/workflows/ci.yml"><img src="https://github.com/clangclan/tailpipe/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue" alt="AGPL-3.0"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4" alt="Windows 10 | 11">
  <img src="https://img.shields.io/badge/macOS-13%2B-555555" alt="macOS 13 이상">
</p>

<p align="center">
  <a href="https://github.com/clangclan/tailpipe/releases/latest"><b>내려받기</b></a> ·
  <a href="#설치">설치</a> ·
  <a href="#macos">macOS</a> ·
  <a href="#사용">사용</a> ·
  <a href="#업데이트">업데이트</a> ·
  <a href="#명령줄-tailpipe-cli">명령줄</a>
</p>

<p align="center">
  <img src="tests/snapshots/side_by_side.png" width="880" alt="Tailpipe 창. 왼쪽은 내 PC, 오른쪽은 상대 PC의 공유 폴더입니다.">
</p>

## 특징

- **양방향**: 어느 PC에서든 보내고 받습니다. 상대 PC가 폴더를 공유하고 있으면 됩니다.
- **빠른 전송**: 여러 연결로 나누어 보내고, 작은 파일은 묶어서 보냅니다. zstd로 압축하되, 이미 압축된 파일은 압축하지 않습니다.
- **검증과 이어받기**:
  - 파일마다 xxh3로 검증합니다.
  - 끊긴 큰 파일은 마지막 체크포인트부터 이어서 받습니다.
  - 크기와 수정 시각이 같은 파일은 건너뜁니다.
- **덮어쓰기 전 확인**: 받는 쪽에 다른 같은 이름 파일이 있으면 전송 전에 물어봅니다.
- **tailnet 안에서만**: Tailscale 주소에서만 연결을 받고, 같은 연결 키를 가진 PC끼리 서로를 확인합니다.
- **자동 조정**:
  - 상대 PC와의 속도와 이 PC의 압축 속도를 한 번 재 두면, 블록 크기·연결 수·버퍼·압축 수준을 그 기기에 맞게 정합니다.
  - 전송 중에는 네트워크와 CPU 중 어느 쪽이 병목인지 보고 압축 수준을 올리거나 내립니다.
- **전송 현황**: 네트워크로 실제 오간 양과 파일 기준 실질 전송량을 그래프로 보여 줍니다.
- **폴더 용량**: 트리와 목록에 파일과 폴더의 용량이 바로 나옵니다. 폴더 용량은 하위 폴더까지 모두 더한 값이고, 계산되는 대로 채워집니다.
- **원클릭 업데이트**: 새 버전이 나오면 버튼 하나로 받아 설치합니다. 서명이 맞는 파일만 설치합니다.

## 설치

Windows 설치 방법입니다. Mac은 [macOS](#macos) 항목을 참고하세요.

1. [최신 릴리스](https://github.com/clangclan/tailpipe/releases/latest)에서 `tailpipe.exe`와 `tailpipe-cli.exe`를 받아 같은 폴더에 둡니다.
2. `tailpipe.exe`를 실행하면 설치 화면이 뜹니다.

   | 항목 | 설명 |
   | :--- | :--- |
   | 연결 키 | 처음 설치하는 PC는 **새로 만들기**를 고릅니다. 다른 PC는 첫 PC의 설정 → 연결 키 → **복사**로 얻은 값을 **다른 PC의 키 붙여넣기**에 넣습니다. 같은 키를 쓰는 PC끼리만 파일을 주고받습니다. |
   | 이 PC의 폴더를 다른 PC와 공유 | 켜면 다른 PC가 이 PC의 폴더로 보내거나 이 폴더에서 받을 수 있습니다. 공유할 폴더를 고르고, **올리기 허용**과 **내려받기 허용**을 정합니다. NAS처럼 늘 켜 두는 PC라면 켜세요. |
   | 바탕 화면 바로 가기 | 모든 사용자의 바탕 화면에 바로 가기를 만듭니다. |

3. **설치**를 누르면 관리자 권한 확인 창(UAC)이 한 번 뜹니다.

> [!NOTE]
> exe에 코드 서명이 없어서, 처음 실행할 때 "Windows의 PC 보호" 창이 뜰 수 있습니다. 이 저장소의 릴리스에서 받은 파일이라면 **추가 정보** → **실행**을 누르세요.

<details>
<summary>설치가 하는 일</summary>

- 프로그램을 `C:\Program Files\Tailpipe`에 복사합니다.
- 설정을 `C:\ProgramData\Tailpipe\tailpipe.toml`에 씁니다.
  - 이 폴더는 관리자와 시스템만 바꿀 수 있고, 다른 사용자는 읽기만 할 수 있습니다.
  - 다른 권한으로 미리 만들어져 있던 폴더(또는 연결 지점)는 `Tailpipe.old-1`처럼 옆으로 옮긴 뒤 새로 만들고, 설치 결과에 알려 줍니다.
- 공유를 켰다면 다음 두 가지를 추가합니다.
  - Windows 서비스 `tailpipe` (자동 시작)
  - 방화벽 규칙 `Tailpipe`: Tailscale 주소에서 들어오는 TCP 47800만 허용합니다.
- 시작 메뉴 바로 가기를 만들고, Windows 설정 → 앱에 Tailpipe를 등록합니다.

다른 경우는 이렇게 동작합니다.

- **설치하지 않고 실행**:
  - `tailpipe.exe` 옆에 `tailpipe.toml`을 만들고 바로 엽니다.
  - 보내기와 받기만 할 수 있습니다. 이 PC의 폴더 공유는 설치해야 켤 수 있습니다.
- **다시 설치**:
  - 제거할 때 설정을 남겼다면, 설치 화면이 남은 설정에서 연결 키, 공유 폴더, 전송 설정을 미리 채웁니다.
  - 설치는 화면의 값만 씁니다. 화면에 없는 설정(포트 등)은 그대로 둡니다.

</details>

## macOS

macOS 13 이상에서 [Tailscale](https://tailscale.com/docs/install/mac)을 연결하세요. Mac에서 Rust stable과 Xcode Command Line Tools를 준비한 뒤, 이 저장소에서 아래 명령을 실행하면 현재 Mac의 아키텍처에 맞는 앱이 만들어집니다.

```sh
sh tools/build-macos.sh
open target/macos/Tailpipe.app
```

로컬에서 빠르게 확인할 때는 `sh tools/build-macos.sh --debug`로 개발용 앱을 빌드할 수 있습니다.

처음 열면 **설정 → 연결 키**에서 상대 기기의 키를 붙여넣거나 새로 만든 뒤 **적용**을 누릅니다. 같은 키를 쓰는 Windows와 Mac 사이에서 상대가 공유 중인 폴더를 열고 **보내기**와 **받기**를 사용할 수 있습니다. 설정 파일의 기본 위치는 `~/.config/tailpipe/tailpipe.toml`입니다.

Mac에서 **보내기**를 시작하면 연결이 성립한 뒤 전송 대상의 원본 파일명과 폴더명을 NFC로 바꿉니다. 받는 쪽에도 NFC 이름이 전달됩니다. 이름이 겹치거나 원본을 바꿀 수 없는 경우 해당 전송을 중단합니다. 다른 기기에서 Mac 공유 폴더를 내려받을 때는 내려받는 쪽에 NFC 이름을 전달합니다.

다른 기기에서 이 Mac의 폴더를 열게 하려면 **설정 → 이 Mac 공유**에서 폴더와 올리기·내려받기 권한을 지정하고 **적용**을 누르세요. 터미널에서 다음 명령을 실행하는 동안 해당 폴더를 공유합니다. 공유 설정을 바꾸면 서버를 다시 실행하세요.

```sh
target/macos/Tailpipe.app/Contents/MacOS/tailpipe-cli serve
```

명령줄에서 `push`, `pull`, `addrs` 등도 같은 `tailpipe-cli`로 실행합니다. GitHub Actions의 macOS 빌드는 Apple Silicon과 Intel용 `Tailpipe.zip`을 각각 아티팩트로 보관합니다.

## 사용

위쪽 막대에서 상대 기기를 고릅니다. 같은 tailnet의 기기가 온라인 여부와 함께 나옵니다. 오른쪽 위에서 화면 배치를 바꿀 수 있습니다.

| 화면 | 쓰는 법 |
| :--- | :--- |
| **나란히** | 왼쪽은 내 PC, 오른쪽은 상대 PC의 공유 폴더입니다. 항목을 고르고 가운데 **보내기 →** / **← 받기**를 누르거나, 한쪽에서 다른 쪽 폴더로 끌어다 놓습니다. Windows 탐색기나 Finder에서 끌어다 놓아도 됩니다. |
| **탐색기** | 왼쪽은 기기 목록, 가운데는 상대 공유 폴더의 트리, 오른쪽은 열린 폴더의 내용입니다. 목록에 없는 기기는 아래 **직접 입력**에 이름이나 주소를 넣습니다. **내려받기**는 받을 폴더를 묻고, **올리기**는 보낼 파일이나 폴더를 고르게 합니다. |

폴더 용량은 목록이 뜬 뒤 하위 폴더까지 세어 채웁니다.

- 세는 중인 폴더는 지금까지 센 값 옆에 회전 표시가 붙습니다. 용량에 마우스를 올리면 파일 수가 나옵니다.
- 읽을 수 없는 폴더가 있으면 `≥ 12.0 GB`처럼 "적어도 이만큼"으로 표시합니다.
- 상대 PC의 폴더 용량은 상대 PC가 셉니다. 상대도 0.4.1 이상이어야 하고, 상대가 전송 중이면 잠시 멈췄다가 이어서 셉니다.
- 내 PC의 네트워크 드라이브는 폴더 용량을 세지 않습니다. 폴더를 접으면 그 아래 계산을 멈춥니다.

전송 대기열은 아래쪽에 있습니다.

- 진행률과 속도를 보여 줍니다.
- 전송을 취소할 수 있고, 실패하거나 취소한 전송은 **다시**로 다시 시작합니다.
- 한 기기와의 전송은 하나씩 차례로 진행합니다.

### 전송 현황

위쪽 막대의 그래프 버튼을 누르면 **전송 현황** 창이 따로 열립니다.

- 최근 5분 동안의 **네트워크**와 **실질** 전송 속도를 선 두 개로 그립니다.
  - **네트워크**: 실제로 네트워크에 오간 바이트입니다. 압축한 뒤의 크기이고, 재전송한 바이트도 들어갑니다.
  - **실질**: 받는 쪽에 저장된 파일 기준 바이트입니다.
  - 압축이 잘 되면 실질이 네트워크보다 높고, 재전송이 많으면 네트워크가 실질보다 높습니다.
- 위쪽 줄에는 압축으로 아낀 양, TCP 재전송 비율, RTT, Tailpipe의 CPU 사용률이 나옵니다.
- 아래 표에는 진행 중인 전송마다 속도, RTT, 재전송, 연결 수·블록 크기·현재 zstd 수준이 나옵니다.

### 같은 이름 파일

받는 쪽에 크기나 수정 시각이 다른 같은 이름 파일이 있으면, 전송을 시작하기 전에 목록을 보여 줍니다.

- 파일마다 양쪽의 크기와 수정 시각을 보여 줍니다.
- 보내는 쪽이 더 새로운 파일은 **미리 체크**해 둡니다.
- 체크한 파일만 덮어쓰고 나머지는 그대로 둡니다.
- Esc를 누르면 그 전송을 취소합니다.
- 크기와 수정 시각이 같은 파일은 묻지 않고 건너뜁니다.

### 설정

오른쪽 위 톱니바퀴를 누르면 설정이 열립니다.

| 항목 | 내용 |
| :--- | :--- |
| 연결 키 | 보기, **복사**, **붙여넣기**, **새로 만들기**. 키를 바꾸면 다른 PC에도 같은 키를 넣어야 합니다. 키는 짝수 자리의 16진수로 32자리 이상이고, 새로 만들면 64자리입니다. |
| 이 PC 공유 | 켜고 끄기, 공유 폴더, 올리기/내려받기 허용, 서비스 상태, **로그 열기** |
| 자동 조정 | 켜면(기본) 측정 결과로 전송 설정을 정합니다. Tailpipe가 있는 기기마다 마지막 측정 결과와 **측정** 버튼이 나옵니다. 측정은 상대와 약 9초 동안 데이터를 주고받아 올리기·내리기 속도와 RTT를 재고, 이 PC의 압축 속도도 잽니다. 측정하지 않은 기기는 설정한 값을 메모리 예산 안에서 씁니다. 전송 중에는 측정할 수 없고, 상대도 0.4.1 이상이어야 합니다. |
| 전송 고급 | 자동 조정을 끄면 나옵니다. 동시 스트림(1–8), zstd 압축 수준(1–19), 블록 크기(1–16 MiB). |
| 정보 | 버전, 설정 파일과 로그 파일의 위치, **제거…** |

설치한 Tailpipe에서 **적용**을 누르면 관리자 권한 확인 창이 한 번 뜹니다. 방화벽 규칙을 추가하지 못해도 설정은 적용하고, 그 사실을 알려 줍니다.

## 업데이트

Windows에 설치한 Tailpipe의 업데이트 방법입니다. Mac에서는 새 버전의 앱을 직접 빌드해 교체합니다.

설치한 Tailpipe는 시작할 때와 6시간마다 새 버전이 있는지 확인합니다. 새 버전이 있으면 위쪽 막대에 **업데이트** 버튼이 나옵니다. 누르면 다음 순서로 진행합니다.

1. 새 버전을 받습니다.
2. 서명을 확인합니다.
3. 관리자 권한 확인 창(UAC) 한 번으로 설치합니다.
4. Tailpipe를 다시 엽니다.

업데이트할 때 참고할 점은 다음과 같습니다.

- 연결 키, 공유 설정, 서비스와 방화벽 규칙은 그대로 둡니다.
- 이 창에서 전송 중이면 업데이트 버튼이 비활성화됩니다.
- 다른 PC가 이 PC의 공유 서비스를 사용 중이면 업데이트하지 않습니다. 전송은 계속되고, 받은 파일은 지워집니다. 전송이 끝난 뒤 업데이트 버튼을 다시 누르세요.
- 0.3.0 이하의 공유 서비스는 진행 중인 전송을 설치기에 알려줄 수 없습니다. 이때 설치기는 서비스에 연결된 PC가 있는지 봅니다. 연결이 없으면 서비스를 멈추고 업데이트합니다. 연결이 있으면 위와 같이 업데이트하지 않으니, 다른 PC의 전송이 끝난 뒤 다시 시도하세요. 전송이 없는데도 계속 거절되면 Windows 서비스에서 Tailpipe를 중지한 뒤 다시 시도하세요.
- 설치 중 문제가 생기면 이전 버전과 공유 서비스를 그대로 되돌립니다. 같은 업데이트를 다시 시도할 수 있습니다.
- 릴리스 파일은 개발자의 키로 서명되어 있습니다. 서명이 맞지 않거나 받은 파일이 서명된 내용과 다르면 설치하지 않습니다.
- 손으로 업데이트하려면 새 버전 `tailpipe.exe`를 실행합니다. "Tailpipe 업데이트" 화면이 뜹니다. 같거나 오래된 버전을 실행하면 설치된 Tailpipe가 열립니다.
- 파일을 주고받는 PC들은 같은 버전으로 맞추세요.

## 제거

Windows **설정 → 앱 → 설치된 앱 → Tailpipe → 제거**를 누릅니다. Tailpipe 설정의 **정보 → 제거…**도 같은 일을 합니다.

- 서비스, 방화벽 규칙, 바로 가기, 프로그램 파일을 지웁니다.
- 설정(연결 키와 공유 폴더 설정)을 지울지는 물어봅니다.
  - **아니요**를 누르면 설정을 남기고, 다시 설치할 때 그대로 씁니다.
  - **예**를 누르면 Tailpipe가 만든 설정 파일과 로그를 지웁니다.
- `C:\ProgramData\Tailpipe`나 `C:\Program Files\Tailpipe`에 공유 폴더나 사용자 파일이 남아 있으면 지우지 않고, 그 위치를 알려 줍니다.

## 명령줄 (`tailpipe-cli`)

창 없이 쓰거나 스크립트에서 쓸 때는 `tailpipe-cli.exe`를 씁니다. `HOST`는 Tailscale 기기 이름(MagicDNS)이나 100.x.y.z 주소이고, 원격 경로는 상대 PC의 공유 폴더 아래 경로입니다.

```powershell
.\tailpipe-cli.exe push D:\Photos\2026 my-nas:backup     # 상대의 backup\2026\... 에 보냄
.\tailpipe-cli.exe push D:\Photos\2026\ my-nas:backup    # 끝에 \ : 폴더 안의 내용만 backup\... 에 보냄
.\tailpipe-cli.exe pull my-nas:backup/2026 E:\Restore    # E:\Restore\2026\... 에 받음
.\tailpipe-cli.exe pull my-nas:backup/2026/ E:\Restore   # 끝에 / : 내용만 E:\Restore\... 에 받음
```

| 옵션 | 뜻 |
| :--- | :--- |
| `--on-conflict ask\|overwrite\|skip` | 받는 쪽에 크기나 수정 시각이 다른 같은 이름 파일이 있을 때 할 일. 기본값 `ask`는 목록을 보여 주고 터미널에서 묻습니다. 터미널이 아니면 목록만 보여 주고 전송하지 않으므로, 스크립트에서는 `overwrite`나 `skip`을 지정하세요. |
| `--streams N` | 병렬 연결 수 (1–8) |
| `--level N` | 보내는 쪽의 zstd 수준 (1–19) |
| `--slab N` | 블록 크기 (MiB, 1–16) |
| `-q` | 진행 표시 끔 |

`--streams`, `--level`, `--slab`은 자동 조정이 고른 값보다 우선합니다. 단, `--level`을 주면 압축 수준을 고정합니다(자동으로 바꾸지 않음).

종료 코드는 다음과 같습니다.

- `0`: 성공
- `1`: 세션 오류
- `2`: 일부 파일 실패 (실패한 파일 목록을 출력합니다)

그 밖의 명령:

```text
tailpipe-cli init [--root DIR] [--force]   # 새 연결 키가 든 tailpipe.toml 만들기
tailpipe-cli keygen                        # 새 연결 키만 출력
tailpipe-cli serve                         # 이 콘솔에서 서버 실행 (Ctrl+C로 끝냄)
tailpipe-cli service install|uninstall|start|stop|status   # Windows 서비스 (관리자)
tailpipe-cli addrs                         # 이 PC의 Tailscale 주소
tailpipe-cli bench HOST                    # HOST와의 속도와 이 PC의 압축 속도를 재서 저장 (약 9초)
```

관리자 권한으로 `tailpipe-cli service install`을 실행하면 선택한 설정을 `C:\ProgramData\Tailpipe\tailpipe.toml`에 적용하고, 서비스는 `Program Files\Tailpipe`에 설치한 CLI를 사용합니다. 이후 공유 설정을 바꾸려면 설치된 설정을 수정하세요.

측정 결과는 Windows의 `%LOCALAPPDATA%\Tailpipe\tuning.json` 또는 Mac의 `~/.config/tailpipe/tuning.json`에 기기별로 저장됩니다. 창 프로그램과 명령줄이 함께 씁니다.

## 설정 파일

주요 항목입니다. 파일은 `tailpipe.toml`이고, 예시는 [`tailpipe.example.toml`](tailpipe.example.toml)에 있습니다.

| 항목 | 기본값 | 설명 |
| :--- | :--- | :--- |
| `psk` | — | 연결 키(64자리 16진수). 서로 통신할 모든 PC에 똑같이 넣습니다. |
| `port` | 47800 | 제어 연결과 데이터 연결이 함께 쓰는 TCP 포트 |
| `server.root` | — | 이 PC가 공유하는 폴더 (서버에 필수) |
| `server.allow_push` / `allow_pull` | true | 들어오는 업로드/다운로드 허용 여부 |
| `server.max_sessions` | 2 | 동시에 받는 세션 수 |
| `transfer.auto` | true | 측정 결과로 아래 전송 값을 정합니다. `false`면 아래 값을 그대로 씁니다. |
| `transfer.memory_budget_mib` | 256 | 자동 조정에서 전송 하나가 쓰는 블록 버퍼의 최대 크기 |
| `transfer.data_streams` | 4 | 병렬 TCP 스트림 수 (자동 조정을 끈 경우). RTT가 50 ms를 넘으면 6–8로 늘립니다. |
| `transfer.zstd_level` | 1 | zstd 수준 (자동 조정을 끈 경우). 링크가 200 Mbps 이하이면 3 정도로 올립니다. |
| `transfer.mtime_tolerance_ms` | 0 | 받는 쪽이 FAT/exFAT이면 2000으로 둡니다. |

설정 파일은 다음 순서로 찾고, 처음 찾은 파일을 씁니다.

1. `--config`로 지정한 파일
2. 환경 변수 `TAILPIPE_CONFIG`
3. exe 옆의 `tailpipe.toml` (설치하지 않고 실행할 때)
4. `C:\ProgramData\Tailpipe\tailpipe.toml` (설치했을 때. Windows가 아니면 `~/.config/tailpipe/tailpipe.toml`)

Windows 공유 서비스의 기본 로그는 설정 파일과 같은 폴더의 `tailpipe.log`입니다. Mac 창의 로그는 기본 설정 파일 옆 `tailpipe.gui.log`에 남습니다. Mac에서 `tailpipe-cli serve`를 실행하면 터미널에 서버 로그가 표시됩니다.

## 직접 빌드하기

macOS에서는 [앱 빌드 명령](#macos)과 `cargo test`를 사용합니다.

Rust(stable)와 Windows SDK가 필요합니다. Windows SDK의 `rc.exe`로 아이콘과 버전 정보를 넣습니다.

```powershell
cargo build --release   # target\release\tailpipe.exe (창), tailpipe-cli.exe (명령줄)
cargo test
```

- 테스트는 같은 프로세스 안에서 127.0.0.1에 서버를 띄워 다음을 확인합니다.
  - push/pull 왕복, 스트림 끊김 복구, 이어받기, 같은 이름 파일 묻기, 전송 대기열
  - 업데이트 서명과 받기
  - 창 그림(`tests/snapshots`) 비교
- 창 그림을 새로 만들려면 `UPDATE_SNAPSHOTS=1`을 설정하고 `cargo test --test gui_snapshots`를 실행합니다.
- 아이콘(`assets/tailpipe.ico`, `assets/tailpipe-256.png`)은 `tools/make_icon.ps1`로 만듭니다.
- 구현 설계는 [docs/design.md](docs/design.md)에 있습니다.

<details>
<summary>릴리스 만들기 (관리자용)</summary>

릴리스는 서명 키가 있는 PC에서 `tools/release.ps1`로 만듭니다.

1. `Cargo.toml`의 버전을 올립니다. 창 그림 두 장(설정, 업데이트 화면)에 버전이 보이므로 `UPDATE_SNAPSHOTS=1`로 `cargo test --test gui_snapshots`를 실행해 다시 만든 뒤, `main`에 커밋해 푸시합니다.
2. `.\tools\release.ps1`을 실행합니다. 스크립트는 다음을 합니다.
   - 빌드
   - `tailpipe-update.json`과 서명 만들기
   - GitHub 릴리스와 태그 `v<버전>` 만들기
   - 루트의 exe 두 개 바꾸기

서명 키는 `%USERPROFILE%\.tailpipe-release\signing.key`에 있고, 저장소에는 넣지 않습니다. 앱에는 이 키의 공개 키가 들어 있습니다. 키를 잃으면 새 키를 넣은 버전을 PC마다 한 번 손으로 설치해야 하니, 안전한 곳에 백업해 두세요.

</details>

## 라이선스

[GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-only)
