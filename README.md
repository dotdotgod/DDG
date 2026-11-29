# DDG Agents

GPUI와 네이티브 `libghostty-vt 1.0.1`을 사용하는 멀티 호스트 데스크톱 터미널·에이전트 워크스페이스입니다. 각 호스트(로컬 Mac · 원격 서버 · Docker 컨테이너)에서 `ddg-terminal-server` + `ddg-agents-host` 한 쌍이 실행되어 PTY와 룸·탭 카탈로그를 지속 보관하며, 공식 GPUI 클라이언트(`native/`)나 OpenRPC 기반 커스텀 클라이언트가 4종 트랜스포트(로컬 소켓 · OpenSSH · `docker exec -i` · 컨테이너 SSHD)로 접속합니다.

## macOS 설치

Apple Silicon은 `ddg-agents-<버전>-darwin-arm64.app.zip`, Intel Mac은 `ddg-agents-<버전>-darwin-x86_64.app.zip`을 선택하세요. 압축을 풀고 `DDG Agents.app`을 쓰기 가능한 Applications 폴더(예: `~/Applications`)로 옮긴 뒤 실행하세요. Intel 최소 macOS는 아직 실기 검증 전입니다(앱 선언 11.0, Ghostty VT Intel 슬라이스 13.0).

Apple Silicon에서 빈 Intel Mac에 SSH 설치하면 CLI와 GUI 모두 클라이언트와 같은 릴리스를 받아 검증합니다. 오프라인에서는 같은 버전의 캐시를 다시 검증하며, 서명되지 않은 바이너리로 대체하지 않습니다.

## Windows MSI 설치

Windows x64용 `ddg-agents-<버전>-windows-x86_64.msi`는 사용자별 설치입니다. 설치 전 PowerShell의 `Get-AuthenticodeSignature -LiteralPath '.\ddg-agents-<버전>-windows-x86_64.msi'`에서 `Status`가 `Valid`인지, 서명자 인증서가 별도로 확인한 DDG 게시자와 일치하는지, 타임스탬프 인증서가 있는지 확인하세요. 게시자를 릴리스 파일 자체에서 처음 신뢰하면 안 됩니다.

검증한 MSI를 실행하거나 `msiexec /i <파일.msi>`로 설치하세요. 관리자 권한 없이 `%LOCALAPPDATA%\Programs\DDG Agents`에 실행 파일 4개와 고지 파일을 설치하고 사용자 `PATH`와 시작 메뉴 바로가기를 추가합니다. 변경된 `PATH`는 새 셸에서 확인하세요. 업그레이드·복구·제거 전에는 세션을 정리하고 GUI, CLI, 호스트, 터미널 서버(core/holder)를 모두 닫으세요. 실행 파일이 잠겨 있으면 설치 프로그램은 자동 종료나 재부팅 예약 대신 실패합니다. 무인 설치(`/qn`)에서도 종료 코드를 확인하세요. 제거는 Windows 설정의 설치된 앱 또는 `msiexec /x <파일.msi>`를 사용합니다. MSI가 추가한 항목만 제거하며 사용자 설정, 상태 및 기존 `PATH`는 보존합니다. MSI 설치에는 `ddg update apply`/`rollback`을 사용하지 마세요.

## Linux: 실행·설치 전에 릴리스 검증

아래 검증에는 Python 3.9+와 OpenSSL 3이 필요합니다. 스크립트 실행에는 GNU/Linux(glibc 2.36 이상), 시스템 CA 번들(`/etc/ssl/certs/ca-certificates.crt`), x86_64 또는 aarch64가 필요합니다. Linux 데스크톱 앱, musl, 이전 glibc 또는 다른 아키텍처의 지원을 의미하지 않습니다. 이 소스에는 운영 설치 키가 아직 없으므로, 운영 키와 지문이 독립 경로로 배포되기 전에는 스크립트 설치를 진행하지 마세요.

1. 신뢰하는 **독립 경로**에서 설치 전용 Ed25519 공개키(SPKI PEM), 키 ID, 공개키 DER SHA-256 지문을 확인합니다. 릴리스, 그 안에 든 스크립트나 키, 또는 이들과 함께 받은 지문만으로는 신뢰를 설정할 수 없습니다. 설치 서명 키는 `ddg update`의 manifest 서명 키와 별개입니다.
2. 사용자만 쓸 수 있는 작업 디렉터리에 공식 `dotdotgod/DDG` 릴리스의 **같은 태그**에서 `SHA256SUMS`, `SHA256SUMS.sig`와 설치할 파일을 다운로드합니다. `curl | sh`는 사용하지 마세요.
3. 다음 예시에서 파일명과 사전에 확인한 값으로 인자를 바꿉니다. `.deb`를 설치할 때는 해당 `.deb` 파일명을 지정합니다. 서명과 체크섬 검증이 모두 성공한 정확한 파일만 실행하거나 설치합니다.

```sh
python3 -I - 'ddg-agents-<버전>-install.sh' '/신뢰한/installer-public.pem' '<key-id>' '<공개키 DER SHA-256>' <<'PY'
import base64, hashlib, json, re, subprocess, sys, tempfile
from pathlib import Path

asset, key, key_id, fingerprint = sys.argv[1:]

def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise SystemExit('Duplicate signature envelope field')
    return result

public = subprocess.check_output(['openssl', 'pkey', '-pubin', '-in', key, '-outform', 'DER'])
if (len(public) != 44 or not public.startswith(bytes.fromhex('302a300506032b6570032100'))
        or hashlib.sha256(public).hexdigest() != fingerprint.lower()):
    raise SystemExit('Not the independently verified Ed25519 public key')
with tempfile.TemporaryDirectory() as temp:
    pin, detached = Path(temp) / 'pin.der', Path(temp) / 'signature'
    pin.write_bytes(public)
    envelope = json.loads(Path('SHA256SUMS.sig').read_bytes(), object_pairs_hook=unique)
    if (not isinstance(envelope, dict) or set(envelope) != {'algorithm', 'key_id', 'value'}
            or envelope['algorithm'] != 'ed25519' or envelope['key_id'] != key_id):
        raise SystemExit('Unexpected signature algorithm or key ID')
    raw = base64.b64decode(envelope['value'], validate=True)
    if len(raw) != 64 or base64.b64encode(raw).decode() != envelope['value']:
        raise SystemExit('Invalid Ed25519 signature encoding')
    detached.write_bytes(raw)
    subprocess.run(['openssl', 'pkeyutl', '-verify', '-pubin', '-keyform', 'DER', '-inkey', pin,
                    '-rawin', '-in', 'SHA256SUMS', '-sigfile', detached], check=True)
sums = Path('SHA256SUMS').read_bytes()
if not sums.endswith(b'\n'):
    raise SystemExit('Missing SHA256SUMS record terminator')
entries = {}
for line in sums[:-1].split(b'\n'):
    match = re.fullmatch(rb'([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._+-]*)', line)
    if not match or match[2] in entries:
        raise SystemExit('Malformed or duplicate SHA256SUMS entry')
    entries[match[2]] = match[1]
with open(asset, 'rb') as f:
    h = hashlib.sha256()
    for block in iter(lambda: f.read(1024 * 1024), b''):
        h.update(block)
if entries.get(asset.encode()) != h.hexdigest().encode():
    raise SystemExit('Missing asset or SHA-256 mismatch')
print(f'Verified: {asset}')
PY
```

`SHA256SUMS.asc`를 사용할 경우 별도로 확인한 기본키·서명 서브키 지문으로 전용 GPG 공개 키링을 구성하고 `gpgv --keyring /절대경로/ddg-installers.gpg SHA256SUMS.asc SHA256SUMS`의 성공과 승인된 서명 지문을 확인한 뒤 같은 방식으로 파일 해시를 대조하세요. 일반 키링이나 릴리스와 함께 받은 미검증 키를 신뢰하지 마세요. 키 교체 시 운영자가 새 키 ID·지문과 이전 키의 중첩/폐기 시점을 독립적으로 안내해야 합니다. 알 수 없거나 폐기된 키라면 중단하고, 새 키를 독립 경로로 확인한 후 새 버전의 스크립트를 검증하는 단계부터 다시 시작하세요. 오래된 스크립트에 키를 임의로 추가하지 마세요.

### 사용자 전용 스크립트 (sudo 없음)

검증에 성공한 뒤 `sh ./ddg-agents-<버전>-install.sh --version <태그>`를 실행하세요. 기본은 `~/.local/bin`에 바이너리 3개, `~/.local/share/doc/ddg-agents/`에 고지 파일을 설치합니다. `--prefix /절대/사용자/경로`는 별도 위치를 선택하며 자동으로 별도 런타임을 구성하지는 않습니다. 태그를 생략하면 기본 `stable`의 최신 공개 릴리스를 사용합니다. `--channel prerelease`는 프리릴리스를 포함합니다. 셸 시작 파일은 수정하지 않으며 필요한 `PATH` 명령을 출력합니다.

재실행은 그 prefix의 `ddg`에 인증된 manifest 해시를 건네 업그레이드를 위임합니다. 설정·상태·런타임 디렉터리는 그대로 사용하며 패키지 관리자 소유 경로, 반쪽 설치, 다른 prefix의 활성 런타임, 해시 바인딩을 지원하지 않는 CLI를 덮어쓰지 않습니다. `--restart-sessions`는 세션 중단을 승인한 경우에만 사용하세요. 구형 CLI는 미검증 태그 전용 업그레이드로 우회하지 말고 독립 검증한 완전한 설치 또는 격리된 새 prefix로 복구하세요. 최초 설치가 중단되면 대상 경로를 확인하고 해당 시도에서 생긴 불완전한 파일만 정리한 뒤 재시도하세요. 상태나 락 파일은 제거하지 마세요. 바이너리 커밋 뒤 고지 갱신만 실패했다면 같은 검증된 버전을 재실행하세요. 일반 CLI 롤백은 스크립트의 고지 파일을 되돌리지 않으므로 롤백한 버전의 검증된 스크립트를 다시 실행해 맞추세요. 제거하려면 세션을 정리하고 프로세스를 중지한 후 해당 prefix에 설치된 세 바이너리와 고지 파일만 삭제하세요.

고지 파일이 설치된 바이너리 버전과 일치하도록 같은 설치의 수동 설치 스크립트, `ddg update apply`, `ddg update rollback`은 병행하지 말고 하나씩 끝낸 뒤 다음 작업을 실행하세요. 스크립트는 업데이터 락을 직접 획득하거나 삭제하지 않습니다.

### Debian/Ubuntu 패키지와 사용자 서비스

검증된 `ddg-agents_<버전>_<arch>.deb` (`amd64` 또는 `arm64`)는 `sudo apt install ./ddg-agents_<버전>_<arch>.deb`로 설치/업그레이드합니다. `/usr/bin`의 바이너리 3개와 문서, **기본 비활성** `ddg-agents-host.service` 사용자 유닛을 설치합니다. 패키지 스크립트는 사용자의 호스트/세션을 시작·중지·재시작하지 않습니다. 이 경로의 업데이트는 `apt`로만 하세요.

- **유닛을 처음 사용하거나 전환할 때:** 세션을 드레인하고 기존 온디맨드 호스트를 정상 종료하세요. 기존 호스트와 유닛을 동시에 띄우지 말고, 유닛과 CLI가 같은 사용자 및 `DDG_*`/XDG 설정·상태·런타임을 사용하는지 확인하세요(사용자 서비스 환경은 현재 셸과 다를 수 있습니다). `systemctl --user daemon-reload` 후 `systemctl --user enable --now ddg-agents-host.service`로 켭니다. `systemctl --user is-active ddg-agents-host.service`와 `systemctl --user show -p MainPID ddg-agents-host.service`를 확인하고, 그 PID의 `/proc/<PID>/exe`가 `/usr/bin/ddg-agents-host`인지, `/usr/bin/ddg --version` 및 `ddg --json status -H local`에서 기대한 버전과 로컬 호스트가 보이는지 확인하세요.
- **업그레이드할 때:** 디스크 파일이 바뀌어도 실행 중인 프로세스는 자동으로 바뀌지 않습니다. 세션을 드레인하고 남은 기존 core/holder도 종료되었는지 확인한 뒤 새 바이너리를 시작하고 위 상태를 다시 확인하세요. `systemctl --user restart ddg-agents-host.service`는 토큰을 보존하는 handoff가 아닙니다. cold start는 기존 브리지 토큰을 복구하지 않고 legacy PTY를 종료할 수 있습니다. `KillMode=process`는 호스트만 중지하므로 살아 있는 터미널 서버/core/holder는 재시작이나 업그레이드되지 않을 수 있습니다.
- **제거할 때:** 서비스를 사용한 각 계정에서 세션을 드레인하고 `systemctl --user disable --now ddg-agents-host.service`를 실행합니다. 남은 DDG 프로세스가 없는지 확인한 후 관리자가 `sudo apt purge ddg-agents`를 실행하고 사용자는 `systemctl --user daemon-reload`로 갱신합니다. 제거는 사용자 설정·상태·런타임 데이터의 삭제를 의미하지 않습니다.

<details>
<summary>설치 스크립트의 오프라인 Bookworm 테스트</summary>

`FIXTURES_DIR`에 실제 Linux T1 바이너리 fixture의 절대 경로를 지정하세요. 하위 `0.1.0`, `0.1.1`, `0.1.1-beta.1` 디렉터리 각각에 `ddg`, `ddg-agents-host`, `ddg-terminal-server`, `THIRD_PARTY_NOTICES.txt`가 필요합니다. 바이너리는 컨테이너의 네이티브 아키텍처(arm64 또는 amd64)와 일치해야 합니다. 이 테스트는 arm64에서만 실행했습니다.

`BOOKWORM_IMAGE`에는 로컬에 준비된 Bookworm 이미지 참조를 지정하세요. 예: `rust:1-bookworm` 또는 재현성을 위해 같은 이미지의 레지스트리 다이제스트로 고정한 참조. 이미지에는 `sh`, Python 3, OpenSSL 3, `ca-certificates` 및 `dpkg` 도구가 필요합니다. 임시 CA/키/HTTPS 서버는 외부 네트워크가 없는 일회용 컨테이너에서만 사용하고, 테스트 설치·업그레이드는 비루트로 실행합니다.

```sh
: "${FIXTURES_DIR:?Set the absolute fixture path}" "${BOOKWORM_IMAGE:?Set a locally available Bookworm image reference}"
docker run --rm --network none --pull never \
  --mount "type=bind,src=$PWD,dst=/repo,readonly" \
  --mount "type=bind,src=$FIXTURES_DIR,dst=/fixtures,readonly" \
  -w /repo "$BOOKWORM_IMAGE" \
  sh -c 'sh -n scripts/release/install.sh && sh -n scripts/release/test-install.sh && sh scripts/release/test-install.sh'
```

</details>

## 워크스페이스 구성

- `crates/ddg-agents-proto`: 9B 바이너리 프레이밍, JSON-RPC 2.0, `pty.*`·`host.*`·`ext.*` 계약 및 OpenRPC 1.3 스키마 자동 생성([schema/ddg-terminal-server.openrpc.json](schema/ddg-terminal-server.openrpc.json), [schema/ddg-agents-host.openrpc.json](schema/ddg-agents-host.openrpc.json))
- `crates/ddg-agents-vt`: Ghostty VT 1.0.1 C ABI 래퍼(`paint()`, `continuation`, `snapshot`, `Relay` 쿼리 필터)
- `crates/ddg-terminal-server`: 단일 호스트 최소 스펙 터미널 서버(Holder + Core 3-Tier, Credit 흐름 제어, 단일 제어권)
- `crates/ddg-agents-host`: 단일 호스트 표준 진입점(룸·탭 카탈로그 `catalog.json`, 스페이스/실행기, zero-parse 스트림 패스스루, `ext.<name>.*` 백엔드 플러그인 호스트)
- `crates/ddg-agents-transport`: 클라이언트 측 4종 멀티 호스트 트랜스포트 크레이트
- `native/`: 공식 GPUI 클라이언트(`ddg-agents-native`)
- `docker/`: 3-stage 최소 비루트 Docker 런타임(`Dockerfile`, `entrypoint.sh`, `sshd_config`, `docker-compose.yml`, `examples/Dockerfile.pi`)

## 문서

- [설치·개발 실행·테스트·Docker](native/README.md)
- [작업 인수인계](docs/HANDOFF.md)
- [제품 요구사항](docs/spec/REQUIREMENTS.md)
- [호스트 세션 설계·실행 기록](docs/plan/host-sessions/README.md)

## 라이선스 및 코드 서명 정책

DDG Agents는 Apache-2.0 [LICENSE](LICENSE)에 따라 배포됩니다. 코드 서명, 개인정보 보호 및 취약점 신고 정책은 [SECURITY.md](SECURITY.md)를 참고하세요.

현재 SignPath 서명은 적용되지 않았으며, 아래 안내는 SignPath Foundation 온보딩 이후 공식 Windows x64 태그 릴리스에만 해당합니다.

Free code signing provided by [SignPath.io](https://signpath.io), certificate by [SignPath Foundation](https://signpath.org).
