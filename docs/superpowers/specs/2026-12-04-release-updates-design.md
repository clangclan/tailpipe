# GitHub 릴리스 원클릭 업데이트 — 설계

## 의도

지금은 새 버전이 나오면 exe를 NAS로 옮겨 PC마다 손으로 실행해 업데이트한다. 상호 인증(design.md #21)처럼 프로토콜이 바뀌면 모든 PC를 같이 올려야 하므로, 각 PC의 Tailpipe가 GitHub 릴리스를 보고 한 번 클릭으로 스스로 올라가게 한다.

## 사용자가 정한 것

- 공개 레포 `clangclan/tailpipe`, 라이선스 AGPL-3.0-only. 커밋 작성자는 clangclan + GitHub noreply 이메일. (반영 완료)
- 업데이트 파일은 **서명 검증**: 이 PC에 둔 키로 서명하고, 앱은 서명이 맞는 파일만 설치한다. GitHub 계정이 털려도 가짜 업데이트를 못 넣는다.
- **시작할 때와 6시간마다 확인**하고, 새 버전이 있으면 상단 바의 "업데이트 0.3.0" 한 번 클릭으로 받기·검증·설치(UAC 1회)·재시작까지 한다.

## 방식 비교 (Approaches)

| 무엇 | 고른 것 | 다른 후보와 버린 이유 |
|---|---|---|
| HTTPS로 받기 | `ureq` 3 (rustls) | WinHTTP 직접 호출은 의존성 0이지만 unsafe 코드가 150줄쯤 늘어난다. `curl.exe` 호출은 진행률과 오류 처리가 빈약하다. ureq는 코드가 짧고 127.0.0.1 HTTP 서버로 테스트하기 쉽다. 대신 exe가 1–2 MB 커진다. |
| 릴리스 만들기 | 이 PC의 `tools/release.ps1` | CI에서 만들려면 서명 키를 GitHub에 넣어야 한다. 그러면 계정이 털렸을 때 서명도 같이 털리므로 서명하는 의미가 없다. |
| 관리자 권한으로 설치할 프로그램 | 받은 새 `tailpipe.exe`의 `admin install --plan` (지금 수동 업데이트와 같은 경로) | 설치된 옛 exe가 검증과 복사를 맡게 하면 새 버전에 생긴 설치 단계를 옛 코드가 모른다. 같은 사용자 권한의 악성 코드는 GUI 자체를 가로챌 수 있으므로, 받은 파일을 검증한 뒤 실행하기 직전에 바꿔치는 공격은 막아도 얻는 것이 없다. |

## 설계

### 릴리스 파일

릴리스 `v<버전>` 하나에 파일 4개를 올린다.

- `tailpipe.exe`
- `tailpipe-cli.exe`
- `tailpipe-update.json`: 버전과 각 exe의 크기·SHA-256을 담는다.
  ```json
  {"version":"0.3.0","files":[{"name":"tailpipe.exe","size":123,"sha256":"…"},{"name":"tailpipe-cli.exe","size":45,"sha256":"…"}]}
  ```
- `tailpipe-update.json.sig`: `"Tailpipe update v1\0"` + json 바이트에 대한 Ed25519 서명 (hex).

키는 이렇게 둔다.

- 공개 키는 `src/update.rs`에 상수로 넣는다.
- 개인 키는 `%USERPROFILE%\.tailpipe-release\signing.key`에 둔다 (레포 밖).
- 키 백업은 사용자가 한다. 키를 잃으면 새 키를 넣은 버전을 PC마다 한 번 손으로 설치해야 한다.

### 확인

- 확인은 설치된 exe로 실행 중일 때만 한다. 포터블 실행과 `--config` 실행에서는 확인하지 않는다.
- 시작하고 5초 뒤에 한 번, 그 뒤 6시간마다 백그라운드 스레드에서 확인한다.
- 확인 순서:
  1. `https://github.com/clangclan/tailpipe/releases/latest/download/tailpipe-update.json`을 받는다. API를 쓰지 않으므로 호출 횟수 제한이 없다.
  2. json에 적힌 버전의 `/releases/download/v<버전>/tailpipe-update.json.sig`를 받는다.
  3. 서명을 검증한다.
  4. `version_newer(json 버전, 내 버전)`이면 업데이트 버튼을 띄운다.
- 실패하면 로그에만 남기고 화면에는 아무것도 띄우지 않는다.
- 받을 수 있는 크기에 상한을 둔다: json 64 KiB, exe 256 MiB.

### 클릭하면

1. 전송이 진행 중이면 버튼을 끄고 "전송이 끝나면 업데이트할 수 있습니다"를 보여 준다.
2. 받기: 두 exe를 `%LOCALAPPDATA%\Tailpipe\update\<버전>\`에 받으면서 버튼에 "업데이트 받는 중 42%"를 보여 준다. 받은 뒤 서명된 json의 크기·SHA-256과 맞는지 검사한다.
3. 설치: 설치된 설정으로 `update_plan()`을 만들고, 받은 `tailpipe.exe admin install --plan`을 관리자로 실행한다 (UAC 1번). 서비스, 설정, 바로가기는 지금의 업데이트 경로가 그대로 처리한다.
4. 결과:
   - 성공하면 설치된 새 `tailpipe.exe`를 사용자 권한으로 띄우고 지금 창을 닫는다.
   - UAC를 취소했거나 실패하면 상단 알림에 이유를 보여 주고, 버튼을 다시 누를 수 있다.
5. 받은 폴더는 설치가 끝나면 지운다. 남은 옛 폴더는 다음 시작 때 지운다.

### 릴리스 만들기

키는 한 번만 만든다. `cargo run --example release-sign -- keygen`으로 키를 만들고, 출력된 공개 키를 `src/update.rs`에 넣는다.

`tools/release.ps1`은 다음 순서로 동작한다.

1. `Cargo.toml`에서 버전을 읽는다.
2. `main` 브랜치이고, 작업 트리가 깨끗하고, `v<버전>` 태그가 아직 없는지 확인한다.
3. `cargo build --release`로 빌드한다.
4. `cargo run --release --example release-sign`으로 json과 sig를 만든다. 개인 키가 앱에 들어간 공개 키와 짝이 맞는지도 확인한다.
5. `gh release create --target <커밋>`으로 태그 `v<버전>`과 릴리스를 함께 만들고 파일 4개를 올린다. 실패해도 태그만 남지 않는다.
6. 게시에 성공하면 루트의 exe 두 개를 새로 바꾼다.

CI는 지금처럼 테스트만 한다.

### 바뀌는 파일

- 새로 만드는 파일: `src/update.rs` (manifest, 서명 검증, 확인, 받기), `examples/release-sign.rs`, `tools/release.ps1`
- 고치는 파일: `src/gui/app.rs` (상단 바 버튼과 상태), `Cargo.toml` (`ureq`, `ed25519-dalek`), `README.md` (설치·업데이트 절), `docs/design.md` (편차 표 한 줄)

### 테스트

- 서명 검증: 맞는 서명, 틀린 서명, 다른 키, json 1바이트 변조, 접두어 없는 서명.
- 버전 비교: 같은 버전이나 옛 버전이면 업데이트를 띄우지 않는다.
- 받은 exe의 크기나 해시가 다르면 설치하지 않고 받은 파일을 지운다.
- 127.0.0.1 HTTP 서버로 확인 → 받기 → 검증을 왕복한다. 404, 너무 큰 파일, 중간에 끊긴 연결도 확인한다.
- GUI 스냅샷: 상단 바의 업데이트 버튼.

### 첫 릴리스

이 기능을 넣은 버전을 **0.3.0**으로 올려 첫 릴리스로 낸다 (제 판단). 지금 PC들에 설치된 버전에는 업데이터가 없으므로, 0.3.0은 PC마다 한 번 손으로 설치해야 한다. 그 뒤부터는 원클릭으로 업데이트된다.

## 하지 않는 것

- 클릭 없는 자동 업데이트
- 포터블 실행본과 리눅스 CLI의 업데이트
- 다운그레이드
- 서명 키 교체 자동화
- 릴리스 노트를 앱 안에 보여 주기 (릴리스 페이지 링크만 둔다)
