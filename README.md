# <img src="assets/logo.svg" alt="" width="40" align="top"> proxy-scraper-checker

![The TUI during a run: per-protocol progress, the fastest proxies so far and logs](assets/tui.png)

A proxy scraper, checker and rotating proxy server written in Rust.

It collects HTTP/SOCKS4/SOCKS5 proxies from any number of sources, verifies each one really works, and writes the survivors out with response times, geolocation and network ownership attached. Or it keeps running and gives your programs working proxies: behind [one address that changes proxies by itself](#rotating-proxy), or through [an API](#api).

## Features

- Async Rust, shipped as a single binary for Windows, Linux, macOS, Android, FreeBSD, NetBSD, illumos, Solaris and OpenHarmony. Nothing to install.
- Proxies are pattern-matched out of raw text, HTML or JSON, so sources need no cleanup as long as host and port stay together. `scheme://user:pass@host:port` and CIDR ranges are understood, from URLs or local files.
- Every proxy has to fetch a real URL _in full_ to survive, so ones that connect and then stall get dropped. Results are deduplicated across sources.
- Each working proxy comes with its response time, and with its exit IP when `check_url` returns one. ASN and city-level geolocation are looked up in offline MaxMind databases, so there are no per-proxy API calls.
- The interactive TUI follows the run through scraping, checking and saving, with per-protocol results, the fastest proxies so far, speed and time left. It rearranges itself for narrow screens, so it also fits a phone held upright. Without a terminal it prints plain logs, with a progress line every 30 seconds of checking, so it also runs under cron and in Docker.
- Output is JSON with metadata, plus ready-to-paste plain text lists.
- In [server mode](#server-mode) it's a rotating proxy for HTTP, HTTPS and SOCKS5 clients and a proxy API with Swagger docs. It keeps checking its proxies, looks for new ones, and replaces a proxy that fails before your program notices.

## Related

If you want proxies without running anything, [monosans/proxy-list](https://github.com/monosans/proxy-list) is updated regularly using this tool.

## Safety warning

Checking opens hundreds of simultaneous connections to untrusted hosts. Your ISP may read that as abusive traffic, and cheap routers can drop connectivity when their NAT table fills. Consider a VPN, and lower `max_concurrent_checks` if a run destabilizes your network.

## Quick start

Every option is documented inline in `config.toml`. The binary reads `config.toml` from the current directory; set `PROXY_SCRAPER_CHECKER_CONFIG` to point it somewhere else. Colors follow the terminal's theme and turn off with `NO_COLOR`.

Pre-built archives are produced by CI from the latest commit on `main` and published as the [latest release](https://github.com/monosans/proxy-scraper-checker/releases/latest), see [Verifying downloads](#verifying-downloads). Open the section for your system.

<details>
<summary>Windows</summary>

1. Download the archive for your processor:

   | Processor                                | Download                            |
   | ---------------------------------------- | ----------------------------------- |
   | 64-bit Intel or AMD (almost every PC)    | [Download][x86_64-pc-windows-msvc]  |
   | ARM64 (Snapdragon and other ARM laptops) | [Download][aarch64-pc-windows-msvc] |
   | 32-bit                                   | [Download][i686-pc-windows-msvc]    |

   Not sure? Open Settings → System → About and look at "System type": `x64-based processor` means 64-bit Intel or AMD, `ARM-based processor` means ARM64, and `32-bit operating system` needs the 32-bit build whatever the processor.

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run `proxy-scraper-checker.exe`. If SmartScreen shows "Windows protected your PC", click "More info", then "Run anyway".

[aarch64-pc-windows-msvc]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-pc-windows-msvc.zip
[i686-pc-windows-msvc]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i686-pc-windows-msvc.zip
[x86_64-pc-windows-msvc]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-pc-windows-msvc.zip

</details>

<details>
<summary>macOS</summary>

1. Download the archive for your processor:

   | Processor                    | Download                         |
   | ---------------------------- | -------------------------------- |
   | Apple Silicon (M1 and newer) | [Download][aarch64-apple-darwin] |
   | Intel                        | [Download][x86_64-apple-darwin]  |

   Not sure? Apple menu → About This Mac shows "Chip: Apple M…" on Apple Silicon and "Processor: … Intel …" on Intel.

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run it from Terminal in that folder:

   ```bash
   ./proxy-scraper-checker
   ```

   If macOS refuses because it cannot verify the developer, clear the download quarantine and run it again:

   ```bash
   xattr -d com.apple.quarantine proxy-scraper-checker
   ```

[aarch64-apple-darwin]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-apple-darwin.zip
[x86_64-apple-darwin]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-apple-darwin.zip

</details>

<details>
<summary>Linux</summary>

1. Run `uname -m` and download the archive from the matching row. The glibc build suits most distributions (Ubuntu, Debian, Fedora, Arch and so on). Each glibc download notes the oldest glibc it runs on (`ldd --version` prints yours). Take the musl build on Alpine, on an older glibc, or if the glibc build refuses to start.

   Several rows share `i686`, `armv7l`, `armv6l` or `riscv64`. On `i686`, take the row without SSE2 only if `grep -w sse2 /proc/cpuinfo` prints nothing. On `armv7l` and `armv6l`, the system has hardware floating point if `/lib/ld-linux-armhf.so.3` (glibc), `/lib/ld-musl-armhf.so.1` or `/lib/ld-musl-armv7.so.1` (musl) exists; otherwise take a row without hardware floating point. The Thumb-2 build also needs `neon` in `/proc/cpuinfo`. On `riscv64`, take the RVA23 build only if the processor implements the RVA23 profile.

   | Processor                                                         | `uname -m`    | glibc                                                   | musl                                       |
   | ----------------------------------------------------------------- | ------------- | ------------------------------------------------------- | ------------------------------------------ |
   | 64-bit Intel or AMD                                               | `x86_64`      | [Download][x86_64-unknown-linux-gnu] (2.17+)            | [Download][x86_64-unknown-linux-musl]      |
   | 64-bit ARM (Raspberry Pi 3 and newer on a 64-bit OS, ARM servers) | `aarch64`     | [Download][aarch64-unknown-linux-gnu] (2.17+)           | [Download][aarch64-unknown-linux-musl]     |
   | 32-bit ARMv7 (Raspberry Pi 2 and newer on a 32-bit OS)            | `armv7l`      | [Download][armv7-unknown-linux-gnueabihf] (2.17+)       | [Download][armv7-unknown-linux-musleabihf] |
   | 32-bit ARMv6 (Raspberry Pi 1, Zero, Zero W)                       | `armv6l`      | [Download][arm-unknown-linux-gnueabihf] (2.17+)         | [Download][arm-unknown-linux-musleabihf]   |
   | 32-bit Intel or AMD                                               | `i686`        | [Download][i686-unknown-linux-gnu] (2.17+)              | [Download][i686-unknown-linux-musl]        |
   | 64-bit RISC-V                                                     | `riscv64`     | [Download][riscv64gc-unknown-linux-gnu] (2.29+)         | [Download][riscv64gc-unknown-linux-musl]   |
   | LoongArch                                                         | `loongarch64` | [Download][loongarch64-unknown-linux-gnu] (2.36+)       | [Download][loongarch64-unknown-linux-musl] |
   | 64-bit PowerPC, little-endian                                     | `ppc64le`     | [Download][powerpc64le-unknown-linux-gnu] (2.17+)       | [Download][powerpc64le-unknown-linux-musl] |
   | 64-bit PowerPC, big-endian                                        | `ppc64`       | [Download][powerpc64-unknown-linux-gnu] (2.17+)         | [Download][powerpc64-unknown-linux-musl]   |
   | 32-bit PowerPC                                                    | `ppc`         | [Download][powerpc-unknown-linux-gnu] (2.17+)           | —                                          |
   | IBM Z                                                             | `s390x`       | [Download][s390x-unknown-linux-gnu] (2.17+)             | —                                          |
   | 64-bit SPARC                                                      | `sparc64`     | [Download][sparc64-unknown-linux-gnu] (2.23+)           | —                                          |
   | 32-bit ARMv5                                                      | `armv5tel`    | [Download][armv5te-unknown-linux-gnueabi] (2.23+)       | [Download][armv5te-unknown-linux-musleabi] |
   | 32-bit x86 without SSE2 (Pentium III, Athlon XP and older)        | `i686`        | [Download][i586-unknown-linux-gnu] (2.17+)              | [Download][i586-unknown-linux-musl]        |
   | 32-bit ARMv7 without hardware floating point                      | `armv7l`      | [Download][armv7-unknown-linux-gnueabi] (2.27+)         | [Download][armv7-unknown-linux-musleabi]   |
   | 32-bit ARMv6 without hardware floating point                      | `armv6l`      | [Download][arm-unknown-linux-gnueabi] (2.17+)           | [Download][arm-unknown-linux-musleabi]     |
   | 32-bit ARMv7 with NEON, Thumb-2 build                             | `armv7l`      | [Download][thumbv7neon-unknown-linux-gnueabihf] (2.23+) | —                                          |
   | 64-bit RISC-V with the RVA23 profile                              | `riscv64`     | [Download][riscv64a23-unknown-linux-gnu] (2.39+)        | —                                          |

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run it from that folder:

   ```bash
   ./proxy-scraper-checker
   ```

[aarch64-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-unknown-linux-gnu.zip
[aarch64-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-unknown-linux-musl.zip
[arm-unknown-linux-gnueabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-arm-unknown-linux-gnueabi.zip
[arm-unknown-linux-gnueabihf]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-arm-unknown-linux-gnueabihf.zip
[arm-unknown-linux-musleabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-arm-unknown-linux-musleabi.zip
[arm-unknown-linux-musleabihf]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-arm-unknown-linux-musleabihf.zip
[armv5te-unknown-linux-gnueabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv5te-unknown-linux-gnueabi.zip
[armv5te-unknown-linux-musleabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv5te-unknown-linux-musleabi.zip
[armv7-unknown-linux-gnueabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv7-unknown-linux-gnueabi.zip
[armv7-unknown-linux-gnueabihf]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv7-unknown-linux-gnueabihf.zip
[armv7-unknown-linux-musleabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv7-unknown-linux-musleabi.zip
[armv7-unknown-linux-musleabihf]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv7-unknown-linux-musleabihf.zip
[i586-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i586-unknown-linux-gnu.zip
[i586-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i586-unknown-linux-musl.zip
[i686-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i686-unknown-linux-gnu.zip
[i686-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i686-unknown-linux-musl.zip
[loongarch64-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-loongarch64-unknown-linux-gnu.zip
[loongarch64-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-loongarch64-unknown-linux-musl.zip
[powerpc-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-powerpc-unknown-linux-gnu.zip
[powerpc64-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-powerpc64-unknown-linux-gnu.zip
[powerpc64-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-powerpc64-unknown-linux-musl.zip
[powerpc64le-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-powerpc64le-unknown-linux-gnu.zip
[powerpc64le-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-powerpc64le-unknown-linux-musl.zip
[riscv64a23-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-riscv64a23-unknown-linux-gnu.zip
[riscv64gc-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-riscv64gc-unknown-linux-gnu.zip
[riscv64gc-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-riscv64gc-unknown-linux-musl.zip
[s390x-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-s390x-unknown-linux-gnu.zip
[sparc64-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-sparc64-unknown-linux-gnu.zip
[thumbv7neon-unknown-linux-gnueabihf]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-thumbv7neon-unknown-linux-gnueabihf.zip
[x86_64-unknown-linux-gnu]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-unknown-linux-gnu.zip
[x86_64-unknown-linux-musl]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-unknown-linux-musl.zip

</details>

<details>
<summary>Android / Termux</summary>

> Install Termux from [F-Droid](https://f-droid.org/en/packages/com.termux/), not Google Play ([why?](https://github.com/termux/termux-app#google-play-store-experimental-branch)).

1. Install with one command:

   ```bash
   bash <(curl -fsSL 'https://raw.githubusercontent.com/monosans/proxy-scraper-checker/main/termux.sh')
   ```

   Running it again updates the binary and resets `config.toml`.

2. Edit the config in a text editor:

   ```bash
   nano ~/proxy-scraper-checker/config.toml
   ```

3. Run it:

   ```bash
   cd ~/proxy-scraper-checker && ./proxy-scraper-checker
   ```

It runs on Android 5.0 and newer. The script picks the right archive by itself. To fetch one by hand, match the output of `getprop ro.product.cpu.abi`:

| `getprop ro.product.cpu.abi` | Download                                                                            |
| ---------------------------- | ----------------------------------------------------------------------------------- |
| `arm64-v8a`                  | [Download][aarch64-linux-android]                                                   |
| `armeabi-v7a`                | [Download][thumbv7neon-linux-androideabi] ([without NEON][armv7-linux-androideabi]) |
| `armeabi`                    | [Download][arm-linux-androideabi]                                                   |
| `x86_64`                     | [Download][x86_64-linux-android]                                                    |
| `x86`                        | [Download][i686-linux-android]                                                      |

[aarch64-linux-android]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-linux-android.zip
[arm-linux-androideabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-arm-linux-androideabi.zip
[armv7-linux-androideabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-armv7-linux-androideabi.zip
[i686-linux-android]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i686-linux-android.zip
[thumbv7neon-linux-androideabi]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-thumbv7neon-linux-androideabi.zip
[x86_64-linux-android]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-linux-android.zip

</details>

<details>
<summary>FreeBSD</summary>

1. Run `uname -m` and download the archive from the matching row. It needs FreeBSD 14 or newer.

   | Processor           | `uname -m` | Download                            |
   | ------------------- | ---------- | ----------------------------------- |
   | 64-bit Intel or AMD | `amd64`    | [Download][x86_64-unknown-freebsd]  |
   | 64-bit ARM          | `arm64`    | [Download][aarch64-unknown-freebsd] |
   | 32-bit Intel or AMD | `i386`     | [Download][i686-unknown-freebsd]    |

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run it from that folder:

   ```bash
   ./proxy-scraper-checker
   ```

[aarch64-unknown-freebsd]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-unknown-freebsd.zip
[i686-unknown-freebsd]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-i686-unknown-freebsd.zip
[x86_64-unknown-freebsd]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-unknown-freebsd.zip

</details>

<details>
<summary>NetBSD</summary>

1. Download [the 64-bit x86 archive][x86_64-unknown-netbsd]. It needs NetBSD 10.1 or newer.

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run it from that folder:

   ```bash
   ./proxy-scraper-checker
   ```

[x86_64-unknown-netbsd]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-unknown-netbsd.zip

</details>

<details>
<summary>illumos</summary>

1. Download [the 64-bit x86 archive][x86_64-unknown-illumos].

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run it from that folder:

   ```bash
   ./proxy-scraper-checker
   ```

[x86_64-unknown-illumos]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-unknown-illumos.zip

</details>

<details>
<summary>Solaris</summary>

1. Run `uname -p` and download the archive from the matching row. It needs Solaris 11.4 or newer.

   | Processor  | `uname -p` | Download                        |
   | ---------- | ---------- | ------------------------------- |
   | 64-bit x86 | `i386`     | [Download][x86_64-pc-solaris]   |
   | SPARC      | `sparc`    | [Download][sparcv9-sun-solaris] |

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. Run it from that folder:

   ```bash
   ./proxy-scraper-checker
   ```

[sparcv9-sun-solaris]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-sparcv9-sun-solaris.zip
[x86_64-pc-solaris]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-pc-solaris.zip

</details>

<details>
<summary>OpenHarmony / HarmonyOS PC</summary>

1. Run `uname -m` and download the archive from the matching row.

   | `uname -m` | Download                               |
   | ---------- | -------------------------------------- |
   | `aarch64`  | [Download][aarch64-unknown-linux-ohos] |
   | `x86_64`   | [Download][x86_64-unknown-linux-ohos]  |

2. Extract the archive to a dedicated folder.

3. Edit `config.toml`.

4. HarmonyOS PC runs only signed programs, and so do some OpenHarmony devices. Sign it there with `binary-sign-tool` from the OpenHarmony SDK:

   ```bash
   binary-sign-tool sign -inFile proxy-scraper-checker -outFile proxy-scraper-checker -selfSign 1
   ```

5. Run it from that folder:

   ```bash
   ./proxy-scraper-checker
   ```

[aarch64-unknown-linux-ohos]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-aarch64-unknown-linux-ohos.zip
[x86_64-unknown-linux-ohos]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-binary-x86_64-unknown-linux-ohos.zip

</details>

<details>
<summary>Docker on Windows</summary>

> The Docker image logs to stdout instead of showing the interactive TUI.

1. Install [Docker Desktop](https://docs.docker.com/desktop/setup/install/windows-install/).

2. Download the archive for your processor:

   | Processor                                | Download                    |
   | ---------------------------------------- | --------------------------- |
   | 64-bit Intel or AMD (almost every PC)    | [Download][docker-amd64]    |
   | ARM64 (Snapdragon and other ARM laptops) | [Download][docker-arm64-v8] |

   Not sure? Open Settings → System → About and look at "System type": `x64-based processor` means 64-bit Intel or AMD, `ARM-based processor` means ARM64.

3. Extract it to a folder and edit `config.toml`.

4. Build and run from that folder:

   ```powershell
   docker compose build
   docker compose up --no-log-prefix --remove-orphans
   ```

Results land in `out` inside that folder; `output.path` is ignored in Docker.

</details>

<details>
<summary>Docker on Linux / macOS</summary>

> The Docker image logs to stdout instead of showing the interactive TUI.

1. Install [Docker Compose](https://docs.docker.com/compose/install/).

2. Run `uname -m` and download the archive from the matching row:

   | Processor                                                    | `uname -m`                  | Download                    |
   | ------------------------------------------------------------ | --------------------------- | --------------------------- |
   | 64-bit Intel or AMD (including Intel Macs)                   | `x86_64`                    | [Download][docker-amd64]    |
   | 64-bit ARM (Apple Silicon Macs, Raspberry Pi on a 64-bit OS) | `aarch64`, `arm64` on macOS | [Download][docker-arm64-v8] |
   | 32-bit ARMv7                                                 | `armv7l`                    | [Download][docker-arm-v7]   |
   | 32-bit Intel or AMD                                          | `i686`                      | [Download][docker-386]      |
   | 64-bit PowerPC, little-endian                                | `ppc64le`                   | [Download][docker-ppc64le]  |
   | 64-bit RISC-V                                                | `riscv64`                   | [Download][docker-riscv64]  |
   | IBM Z                                                        | `s390x`                     | [Download][docker-s390x]    |

3. Extract it to a folder and edit `config.toml`.

4. Build and run from that folder. The build arguments make the files in `./out` belong to your user:

   ```bash
   docker compose build --build-arg UID=$(id -u) --build-arg GID=$(id -g)
   docker compose up --no-log-prefix --remove-orphans
   ```

Results land in `./out`; `output.path` is ignored in Docker.

[docker-386]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-386.zip
[docker-amd64]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-amd64.zip
[docker-arm-v7]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-arm-v7.zip
[docker-arm64-v8]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-arm64-v8.zip
[docker-ppc64le]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-ppc64le.zip
[docker-riscv64]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-riscv64.zip
[docker-s390x]: https://github.com/monosans/proxy-scraper-checker/releases/latest/download/proxy-scraper-checker-docker-s390x.zip

</details>

<details>
<summary>Build from source</summary>

1. Install the Rust toolchain, see <https://rust-lang.org/tools/install/>

2. Clone the repository:

   ```bash
   git clone https://github.com/monosans/proxy-scraper-checker.git
   cd proxy-scraper-checker
   ```

3. Build and run it with the TUI:

   ```bash
   cargo run --features tui --release --locked
   ```

   Leave out `--features tui` to get plain log output instead of the interactive interface.

The binary lands in `target/release/proxy-scraper-checker` on Linux/macOS, or `target\release\proxy-scraper-checker.exe` on Windows.

</details>

## Server mode

By default the program finds working proxies, saves them to files and exits. In server mode it keeps running, keeps the proxies fresh and gives them to your programs.

1. Set `mode = "server"` in `config.toml`. In Docker, skip this step.

2. Start the program as usual. In Docker, start the `server` service from the folder with `compose.yaml`:

   ```bash
   docker compose build server # on Linux and macOS, add --build-arg UID=$(id -u) --build-arg GID=$(id -g)
   docker compose up -d server
   ```

   `docker compose logs -f server` shows what it's doing, and `docker compose stop server` stops it.

3. Try it:

   ```bash
   curl -x http://127.0.0.1:8833 https://ipv4.icanhazip.com
   curl http://127.0.0.1:8833/proxy
   ```

   After the first start, give it a minute to find proxies. Later starts begin with the saved ones, if `output.txt` is on in `config.toml`.

In a terminal, the TUI shows the addresses to connect to, how many proxies work and from which countries, the best of them, how many requests went through and when the sources are read next. Press `q` to stop the server.

![The TUI in server mode: addresses, working proxies by protocol and country, requests, the best proxies and logs](assets/tui-server.png)

The `[server]` section of `config.toml` has the port, the password and the countries to use. The [files in `out`](#output) are brought up to date every 10 minutes and when you stop it. They have every proxy that worked within the last hour.

### Rotating proxy

Enter `127.0.0.1` and port `8833` as an HTTP or SOCKS5 proxy in your browser or program:

```python
import requests

proxy = "http://127.0.0.1:8833"
print(requests.get("https://ipv4.icanhazip.com", proxies={"http": proxy, "https": proxy}).text)
```

- Every new connection goes out through another proxy. With `http://` sites, every request does.
- To stay with one proxy, use `session` from the table below.
- If a proxy fails or is slow to answer, the next one takes over by itself.
- SOCKS4 proxies are the last resort, unless you ask for them with `protocol-socks4`. Most of them can't look up site names, so the computer with the server does it, and its DNS server sees which sites you open. To never use them, ask for `protocol-http` or `protocol-socks5`, or turn off `scraping.socks4` in `config.toml`.
- `https://` sites stay encrypted all the way, so a proxy can't read or change them. With `http://` sites it can: never send passwords there.

To choose the proxies, put what you want into the username, joined with `-`.

| Part            | Meaning                                                            |
| --------------- | ------------------------------------------------------------------ |
| `country-us,gb` | Only these countries, by two-letter code                           |
| `protocol-http` | Only this protocol: `http`, `socks4` or `socks5`                   |
| `max_latency-2` | Only proxies that take at most 2 seconds for a whole request       |
| `session-anna`  | The same proxy every time while it works. The name can be any word |

For example, a proxy from the US or the UK that stays the same:

```bash
curl -x http://country-us,gb-session-anna@127.0.0.1:8833 https://ipv4.icanhazip.com
```

If no proxy matches, you get an error, never a proxy from another country.

### API

Open <http://127.0.0.1:8833/docs> to see and try everything in Swagger. The OpenAPI schema is at `/openapi.json`.

| Address        | What you get                                                       |
| -------------- | ------------------------------------------------------------------ |
| `/proxy`       | The next proxy as JSON                                             |
| `/proxies`     | All working proxies as JSON, the best first                        |
| `/proxy.txt`   | The next proxy as text, such as `socks5://1.2.3.4:1080`            |
| `/proxies.txt` | All working proxies as text, one per line                          |
| `/status`      | How many proxies there are, and how long ago the sources were read |

The first four take `country`, `protocol` and `max_latency`, for example `/proxies.txt?country=US,GB&protocol=socks5`.

The JSON has the same fields as [`proxies.json`](#output), network owner and location included.

### How it stays fresh

- Every proxy is checked again after about 30 seconds, and then less and less often, down to about every 10 minutes. When a reliable one fails, the next check is about 30 seconds away again. Checks wait for their turn when `max_concurrent_checks` is low for the number of proxies. Proxies that keep failing are dropped.
- The sources are read again every hour, or sooner when half of the proxies are gone.
- Most proxies in public lists never work. One that failed three times in a row is only checked about every sixth time from then on, unless it worked within the last day. That saves about three quarters of the checks, and a restart doesn't forget it.
- The fastest and most reliable quarter of the proxies takes turns, or 10 if the quarter is smaller.
- New ASN and geolocation databases are downloaded along with the sources. Every proxy then gets its network owner and location from them.

### Open it to other computers

By default only your computer can connect.

1. Set `password` in `config.toml`. Without one, strangers will find the server and use it.
2. Set `host = "0.0.0.0"` in `config.toml`. In Docker, remove `127.0.0.1:` from the port in `compose.yaml` instead.
3. Restart the program. In Docker, run `docker compose up -d --force-recreate server`.
4. Connect with the password. The username is `any`, or [what you want from the proxy](#rotating-proxy):

   ```bash
   curl -x http://any:password@192.168.1.10:8833 https://ipv4.icanhazip.com
   curl -u any:password http://192.168.1.10:8833/proxy
   ```

> [!WARNING]
> The password itself travels unencrypted, as with any HTTP or SOCKS5 proxy. Over the internet, connect through a VPN such as Tailscale or WireGuard, or through an SSH tunnel.

## Verifying downloads

Every archive is built by GitHub Actions from the public source and published by the [CI workflow](.github/workflows/ci.yml) straight from GitHub's runners, never from someone's computer:

- Each release links to a build provenance attestation that GitHub signs through [Sigstore](https://www.sigstore.dev/). It lists the SHA-256 of every archive together with the commit and the workflow run that built it, and only that workflow run could have produced the signature. Whatever went into a build, the source and the workflow included, is therefore in the public history of this repository.
- Releases are [immutable](https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases): once published, their files cannot be replaced.

To check a downloaded archive without installing anything:

1. Compute its SHA-256: `Get-FileHash <archive>` in PowerShell, `shasum -a 256 <archive>` on macOS, `sha256sum <archive>` on Linux and Termux, `sha256 <archive>` on FreeBSD.
2. Open the "Build provenance" link in the notes of the [latest release](https://github.com/monosans/proxy-scraper-checker/releases/latest) and find the same hash next to the archive name. The page also shows the commit and the workflow run it was built from. Only the latest release is kept; attestations of older builds stay on the [attestations page](https://github.com/monosans/proxy-scraper-checker/attestations).

To check the signature itself, use the [GitHub CLI](https://cli.github.com/):

```bash
gh attestation verify <archive> \
  --repo monosans/proxy-scraper-checker \
  --signer-workflow monosans/proxy-scraper-checker/.github/workflows/ci.yml
```

The Docker images are attested the same way, and the prebuilt Docker archives pin the image by digest, so `docker compose build` uses exactly the image CI built.

## Keys

| Key                  | Action                                                                |
| -------------------- | --------------------------------------------------------------------- |
| `q`, `ESC`           | Stop the run and save the working proxies found so far. Again to quit |
| `Ctrl-C`             | Stop the run and leave the TUI at once. The save still happens        |
| `↑`, `PageUp`, `k`   | Scroll the logs up                                                    |
| `↓`, `PageDown`, `j` | Scroll the logs down                                                  |
| `End`                | Back to the latest log lines                                          |

The server quits by itself once it has stopped and saved its proxies.

## Output

```
out/
├── proxies.json          working proxies with metadata, compact
├── proxies_pretty.json   the same data, indented
└── proxies/
    ├── all.txt           every proxy, with its protocol prefix
    ├── http.txt          one file per enabled protocol, no prefix
    ├── socks4.txt
    └── socks5.txt
```

A text line is `host:port`, or `username:password@host:port` for a proxy that needs credentials, with `protocol://` in front of either in `all.txt`.

The JSON files hold an array of entries like this one:

```json
{
  "url": "socks5://1.2.3.4:1080",
  "protocol": "socks5",
  "username": null,
  "password": null,
  "host": "1.2.3.4",
  "port": 1080,
  "timeout": 0.42,
  "reliability": 0.83,
  "exit_ip": "5.6.7.8",
  "asn": {
    "autonomous_system_number": 12345,
    "autonomous_system_organization": "Example Networks"
  },
  "geolocation": {
    "country": { "iso_code": "US", "names": { "en": "United States" } },
    "city": { "names": { "en": "Chicago" } },
    "location": { "latitude": 41.85, "longitude": -87.65, "time_zone": "America/Chicago" }
  }
}
```

`timeout` is how long the whole request took, in seconds: connection, request and the complete response. That is also what `sort_by_speed` orders by. In server mode, proxies that often fail come after those that rarely do.

`reliability` is how likely the next request is to work, from 0 to 1. Only server mode checks proxies often enough to tell, so after a single run it's `null`.

`exit_ip` is the address the target site actually saw, so comparing it with `host` spots proxies that forward through somewhere else.

`exit_ip`, `asn` and `geolocation` are only filled in when `check_url` returns an IPv4 exit address, so pointing it at an ordinary web page leaves all three `null`. A database that fails to download doesn't stop the run: the copy from an earlier run is used, and without one its field stays `null`. `geolocation` mirrors the GeoLite2 City record (abbreviated above); fields the database has no data for are omitted, and names are English only.

Stopping a run early writes out the working proxies found so far, whether from the [keys](#keys) above or with `Ctrl-C` or `SIGTERM` when there is no TUI. A run that ends with no proxies to write leaves the previous run's files as they were.

`proxies_pretty.json` is replaced last. To do something with every new list, such as publishing it, wait for that file to change: the others are up to date by then, except one that couldn't be saved, which the log tells.

With `sort_by_speed = false` the text files list the same proxies in the same order on every run, so committing them to a repository shows a diff only when the list changed.

## Sponsors

<!-- |     |     |
| --- | --- |
|     |     | -->

Want your name in this section? Support the project and it goes here.

### Support this project

Star the repository so other people can find it. If you are interested in sponsoring, [DM me on Telegram](https://t.me/monosans).

## License

[MIT](LICENSE)

The binaries contain third-party code under its own licenses, listed in `LICENSE-THIRD-PARTY`. CI generates it for every build, and it comes with `LICENSE` in every release archive and next to the binary in `/app` of the published Docker image. An image you build yourself includes it only if the file is in your checkout.

The ASN and geolocation databases are not part of the binaries: the program downloads them at run time. They are GeoLite Data, covered by the [GeoLite End User License Agreement](https://www.maxmind.com/en/geolite2/eula).

_This product includes GeoLite Data created by MaxMind, available from <https://www.maxmind.com>._
