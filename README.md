# sammen

[日本語（詳しい説明）](README.ja.md)

Serverless watch parties for [mpv](https://mpv.io). *Sammen* is Norwegian for "together".

Everyone plays the video on their own PC with mpv and yt-dlp. Only play/pause, seeks, position, speed and chat go over the network, peer-to-peer via [iroh](https://iroh.computer).

- Join with a five-word room code such as `acorn-blimp-cider-dusk-ember`
- Anyone can pause, seek or change the speed, and everyone follows
- If someone is buffering, the others wait (up to 30 seconds)
- Plays YouTube, Niconico and other yt-dlp sites, bilibili, and local files (streamed to guests who don't have them)
- Command-line (`sammen`) and GUI (`sammen-gui`) versions, which work together in the same room

## Install

Download the Linux x86_64 archive from [Releases](../../releases), then:

```sh
tar xzf sammen-*-x86_64-linux.tar.gz
cd sammen-*-x86_64-linux
./sammen-gui    # or ./sammen
```

The binaries are built on Arch Linux and need a recent glibc: 2.39+ for `sammen`, 2.43+ for `sammen-gui`. On older distributions, build from source.

You also need mpv and yt-dlp. On Arch:

```sh
sudo pacman -S mpv yt-dlp
sudo pacman -S chromium python-playwright   # optional: for sites yt-dlp does not support
```

### Build from source

```sh
cargo build --release --features gui   # omit --features gui for the CLI only
```

The binaries are written to `target/release/`. Windows is not supported.

## Usage

With the GUI, choose **Host a room** or **Join a room**. With the CLI:

```sh
sammen host 'https://www.youtube.com/watch?v=...'   # or a local file; prints a room code
sammen join acorn-blimp-cider-dusk-ember
```

Control playback in the mpv window as usual. In the terminal, type to chat, or use a command:

| Command | Action |
|---|---|
| `/load <URL or file>` | Change the video for everyone (guests need the host's `--allow-guest-load`) |
| `/quality <best\|1080\|720\|...>` | Change your own maximum quality |
| `/name <name>` | Change your display name |
| `/who`, `/status` | Show members or sync status |
| `/open` | Reopen the player |
| `/quit` | Leave |

Run `sammen --help` for all options.

## Good to know

- Anyone with the room code can join, so share it only with people you trust.
- Connections are direct when possible, so other members may see your IP address. Use `--relay-only` (GUI: **Hide my IP address**) to avoid this.
- The room ends when the host leaves.
- Everyone should use the same version of sammen.
- DRM-protected videos are not supported.

## License

[MIT](LICENSE). The room-code word list (`src/words.txt`) is based on the [EFF short wordlist](https://www.eff.org/dice), licensed under CC BY by the Electronic Frontier Foundation.
