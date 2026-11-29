# xmeta 0.7.0

## Attribute indexes

- Filter and sort file properties using a persistent local SQLite index. File properties continue to live in native metadata on each file.
- Use `xmeta index sync PATH` to build or refresh an index and `xmeta query PATH --index cached` to query the last synchronized state. Use `xmeta index status PATH` to inspect it or `xmeta index clear PATH` to remove it.
- The default `auto` mode checks the directory for changes before indexed scans. Use `--index none` for a live scan. Queries by exact file path read directly from the filesystem.
- Explicit index paths are bound to their directory, namespace and ignore rules. Opening an unrelated file or an incompatible cache reports an error.
