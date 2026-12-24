# WebDAV

An Ice Commander plugin that adds WebDAV servers as a connection kind. It claims
no file extension: a WebDAV filesystem is reached by connecting to a server and
no other way.

## What it registers

One connection kind, `webdav`, described by `src/webdav-fs/documents/webdav.json`.
The host draws that form; the plugin never touches a widget. The form collects a
connection name, the URL, a user and password, and a remote path to open at. A
hidden `port` field defaults to 443 and is written on commit. The connections
list and the drives list draw `src/webdav-fs/assets/webdav.svg`, which the
plugin registers at init as an asset owned by `ic-webdav-fs`.

Summary lines show the URL, falling back to `host`.

## What it does

One handle is one open connection. Calls may arrive on a worker thread, so
nothing in the filesystem calls back into the host. The wire side is blocking
HTTP through `reqwest` with rustls, with Basic authentication when a user is
set:

| the panel asks | the server is asked |
|---|---|
| list a folder | `PROPFIND`, `Depth: 1` |
| read a file | `GET` |
| write a file | `PUT` |
| new folder | `MKCOL` |
| delete | `DELETE`, where a 404 counts as done |
| rename | `MOVE` with `Destination` and `Overwrite: T` |
| copy inside the server | `COPY`, the same way |

The mount reports itself writable. A failed call keeps its reason on the handle,
and `last_error` returns it. Files travel piece by piece; an upload that is
abandoned breaks its connection off, so the server never takes it for a whole
file.

A server that wants a slash after a folder is asked again with one. Any other
redirect of a call that changes something is reported, not followed.

The connect and response limits come from the application: 20 seconds unless it
says otherwise, and 0 is no limit. The response limit is for a server that falls
silent, not for the whole file.

The `PROPFIND` answer goes through an XML parser, so the server may give the
`DAV:` names any prefix. Each `response` is searched for `href`,
`getlastmodified`, `getcontentlength` and `collection`. `href` is
percent-decoded, and the folder that was asked about is dropped from its own
listing. `getlastmodified` is parsed as RFC 2822, which covers the HTTP date the
specification requires; any other format reads as zero.

There is no shell, and the filesystem cannot be opened inside a file of another
one.

## Known limitations

- Of the form, the mount reads only `url` (or `host` when `url` is missing),
  `user` and `pass`. `port` is stored but not used; the port comes from the URL.
  `remote_path` is applied by the host, not by the mount.
- TLS trusts only the bundled webpki root certificates, not the system store,
  and there is no option to accept a self-signed certificate.
- The tests check opening, the operation table and host refusal; none of them
  talks to a server or exercises the `PROPFIND` parser.

## Building

```sh
./build.sh
./test.sh
./deploy-local.sh
```

`build.sh` builds in release for the host platform and copies the library into
`bin/`: `libic_webdav_fs.dylib` on macOS, `libic_webdav_fs.so` on Linux,
`ic_webdav_fs.dll` on Windows. `test.sh` runs `cargo test --workspace`.
`deploy-local.sh` copies the library into the folder the application loads
plugins from (`IC_PLUGIN_DIR` overrides it), then switch it on in
**Settings → Plugins** and restart.

The version the plugin reports comes from `package.json`. `npm run gen-version`
writes it into `version.rs`.

## Licence

The code is MIT or Apache-2.0, at your option. The icon in
`src/webdav-fs/assets/` is Icons8 artwork and is not covered by either licence;
see [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md). Contributions are taken
under the [DCO](DCO); sign off with `git commit -s`.
