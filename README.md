# Seadexerr

A Prowlarr indexer for [Seadex](https://seadex.moe/) torrents. Always get the best Seadex release.

> [!IMPORTANT]
> This is a fork of [Ryder-C/seadexerr](https://github.com/Ryder-C/seadexerr) that
> only returns releases marked Dual Audio on Seadex and skips packs labelled as
> remuxes. If that leaves nothing for a show or movie, it returns nothing. Set
> `require_tags = []` or `exclude_remuxes = false` in `scoring.toml` to turn these
> off. It can also [replace older releases](#replacing-older-releases).

> [!NOTE]
> Seadexerr tags every release with the indexer flags `Freeleech25`, `DoubleUpload`,
> `Internal` and `Scene`. Releases from other indexers almost never have all four.

## Docker Compose

```yaml
services:
  seadexerr:
    image: ghcr.io/applepiefly/seadexerr:main
    container_name: seadexerr
    environment:
      - SONARR_BASE_URL=http://localhost:8989/
      - SONARR_API_KEY=<your api key here>
      - RADARR_BASE_URL=http://localhost:7878/
      - RADARR_API_KEY=<your api key here>
    volumes:
      - ./data:/data
```

<details>
<summary>Advanced Configuration</summary>
Most can be left as default

| Variable                    | Default                                                              | Purpose                                                                                                     |
| --------------------------- | -------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `SONARR_API_KEY`            | (optional\*)                                                         | Sonarr API key used to resolve series titles. Required if using Sonarr.                                     |
| `SONARR_BASE_URL`           | `http://localhost:8989/`                                             | Base URL for your Sonarr instance.                                                                          |
| `RADARR_API_KEY`            | (optional\*)                                                         | Radarr API key used to resolve movie titles. Required if using Radarr.                                      |
| `RADARR_BASE_URL`           | `http://localhost:7878/`                                             | Base URL for your Radarr instance.                                                                          |
| `SEADEXERR_HOST`            | `0.0.0.0`                                                            | Interface the HTTP server listens on.                                                                       |
| `SEADEXERR_PORT`            | `2071`                                                               | TCP port Seadexerr binds to. Must be a valid `u16`.                                                         |
| `SEADEXERR_PUBLIC_BASE_URL` | (optional; falls back to `http://{SEADEXERR_HOST}:{SEADEXERR_PORT}`) | Base URL advertised in the Torznab feed. Set when running behind a reverse proxy.                           |
| `PLEX_TOKEN`                | (optional)                                                           | Plex token used to show your own posters. See [Library Page](#library-page).                                |
| `PLEX_URL`                  | `http://localhost:32400/`                                            | Base URL for your Plex server.                                                                              |
| `QBITTORRENT_URL`           | (optional)                                                           | qBittorrent address, to also show downloads that Sonarr didn't start. See [Library Page](#library-page).    |
| `QBITTORRENT_USERNAME`      | (optional)                                                           | Not needed if qBittorrent lets Seadexerr's address in without a login.                                      |
| `QBITTORRENT_PASSWORD`      | (optional)                                                           | Same as above.                                                                                              |
| `AB_PASSKEY`                | (optional)                                                           | AnimeBytes passkey. See [AnimeBytes Support](#animebytes-support).                                          |

\* At least one of `SONARR_API_KEY` or `RADARR_API_KEY` must be provided. If only one is provided, the other service is disabled.

### Docker Secrets

`SONARR_API_KEY`, `RADARR_API_KEY`, `AB_PASSKEY`, `PLEX_TOKEN` and `QBITTORRENT_PASSWORD` can also be read from a file by appending `_FILE` to the variable name. Set either the variable or its `_FILE` variant, not both.

```yaml
services:
  seadexerr:
    image: ghcr.io/applepiefly/seadexerr:main
    environment:
      - SONARR_API_KEY_FILE=/run/secrets/sonarr_api_key
    secrets:
      - sonarr_api_key

secrets:
  sonarr_api_key:
    file: ./sonarr_api_key.txt
```

</details>

## Prowlarr & Sonarr Integration

In Prowlarr:

1. Click on **Add Indexer**
2. Search for **Generic Torznab** and click it
3. Change **Name** to `Seadexerr`
4. Set **Url** to `http://seadexerr:2071`
5. Click **Test** and **Save**

In Sonarr or Radarr:

1. Go to **Settings → Custom Formats**
2. Create a new **Custom Format** named `Seadex`
3. Add four **Indexer Flag** conditions, one for each of `Freeleech25`, `DoubleUpload`,
   `Internal` and `Scene`
4. Check **Required** on all four (leave **Negate** unchecked)
5. Click **Test** and **Save**
6. Go to **Settings → Profiles**
7. Click on your profile and give a high score to Seadex (Ex: 5000)

## Release Scoring

When several releases exist for the same entry, Seadexerr picks the one you'd
prefer. By default it favors the Best release, unless its episodes are well over
3 GB and there is a smaller one. To change what wins, make a `scoring.toml` in
your data directory.

See [`example_scoring.toml`](example_scoring.toml) for a fully commented file.
Every option has a default, so keep only what you care about.

## Replacing Older Releases

All Seadex releases get the same custom format score, so Sonarr keeps an old one
when Seadex picks a new best. Set `prefer_newer = "on"` in `scoring.toml` to have
Seadexerr add `SeaDexNewer` to the title of a best release that is newer than the
one your files came from, once that one is no longer marked Best. Then, in Sonarr:

1. Create a **Custom Format** named `Seadex Newer` with a **Release Title**
   condition of `\bSeaDexNewer\b`
2. In your profile, give it a score of 1000
3. Raise **Upgrade Until Custom Format Score** to your Seadex score plus 1000

Imported files don't keep the marker, so the next new best can replace them too.
Seasons with any file that didn't come from Seadex are left alone. Use
`prefer_newer = "log"` first to see what would be replaced. This only applies to
Sonarr.

## Library Page

Open `http://seadexerr:2071/` in a browser to see the anime in Sonarr with the
release each season has and everything Seadex lists for it. A file counts as being
from a Seadex release when their sizes match exactly. 
**Download** has Sonarr search for the season and grab that release, even if Sonarr
wouldn't upgrade to it by itself. The new files then replace the ones you have. The
page has no login, so don't expose it to the internet.

Seasons in Sonarr's queue show their progress. Set `QBITTORRENT_URL` to include
Seadex releases you added to qBittorrent yourself.

It uses Sonarr's posters. Set `PLEX_URL` and `PLEX_TOKEN` to use the show and
season posters you chose in Plex instead.

## AnimeBytes Support

Seadexerr can also serve AnimeBytes releases listed on Seadex. Set
`AB_PASSKEY` to your AnimeBytes passkey to enable it.

> [!NOTE]
> I rely on issue reports to find and fix AnimeBytes-specific breakage.

This project uses [AniBridge Mappings](https://github.com/anibridge/anibridge-mappings).

Contributions and feature suggestions are welcome. Open an issue or submit a pull request to get involved.
