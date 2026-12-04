// Invoice Tally — first-party pack (soryn.plugins.invoice-tally).
//
// Reads an invoice file through the app.v1.fs facade, counts the
// invoice headers in it, and returns the tally. The file-workflow
// pack in the first-party set: it demonstrates the facade read path —
// manifest-declared grants, re-checked at the operation — that most
// file plugins copy.
//
// The facade denies any path outside the manifest's fs_read grant
// before the bridge is asked; this script never touches the host
// filesystem itself.

// EDIT: the file to tally. The manifest grants /scans by default; a
// different folder means editing the grant in plugin.toml too, and the
// facade re-checks the path against it on every read.
let INVOICE_PATH = "/scans/invoices.txt";

let content = app.v1.fs.read(INVOICE_PATH);

// The format is the one the e2e fixture uses: one "Invoice NNNN"
// header per invoice. Split on the header word; the count is the
// splits minus the leading fragment.
let parts = content.text.split("Invoice");
let count = parts.len() - 1;

#{
    path: content.path,
    invoices: count,
    bytes: content.text.len(),
}
