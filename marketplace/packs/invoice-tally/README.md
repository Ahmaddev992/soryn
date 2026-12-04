# Invoice Tally

Counts the invoice headers in a scans file and returns the tally. The
file-workflow pack in the first-party set: it demonstrates the
`app.v1.fs` facade read path that most file plugins copy.

## What it does

1. Reads `/scans/invoices.txt` through the facade — the bridge reads
   it host-side, and the path is re-checked against the manifest's
   grant at the read itself, not just at load.
2. Counts `Invoice` headers in the file (one per invoice, the format
   the e2e fixture uses).
3. Returns the path, the count, and the byte length — rendered on the
   plan strip by whatever invoked the plugin.

## Capabilities it asks for

| Capability | Grant | Why |
| ---------- | ----- | --- |
| File read | `/scans` | Read the invoice file the user points it at |

That is the whole list. The manifest declares it before install;
nothing outside it can run, and a read of any path outside `/scans`
is denied at the operation — mid-script, before the bridge is asked.

## Editing

Change the folder by editing `fs_read` in `plugin.toml` and
`INVOICE_PATH` in the script together. The facade re-checks the path
against the grant on every read, so a script pointed at a folder the
manifest does not grant fails typed, loudly, at the operation.
