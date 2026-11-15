import re, sys
base = sys.argv[1]
p = base + '/classifier.rs'
raw = open(p, encoding='utf-8', newline='').read()
crlf = '\r\n' in raw
nl = '\r\n' if crlf else '\n'
L = raw.split(nl)
ranges = {'culprit': [(532, 537), (550, 624)], 'approval': [(1409, 1463), (1539, 1574)], 'verify_client': [(1576, 1667)]}
heads = {'culprit': '//! The culprit of a parked line: which piece stopped it, and why.',
         'approval': '//! The push/merge/deploy approval helpers: which piece of a line hits one.',
         'verify_client': "//! Recognition of the daemon's own `--verify` client calls."}
drop = set()
for name, rs in ranges.items():
    out = [heads[name], '', 'use super::*;', '']
    for a, b in rs:
        chunk = L[a - 1:b]
        chunk = [re.sub(r'^fn ', 'pub(super) fn ', l) for l in chunk]
        chunk = [l.replace('    fn with_culprit', '    pub(super) fn with_culprit') for l in chunk]
        out += chunk + ['']
        drop.update(range(a, b + 1))
    open(base + '/classifier/' + name + '.rs', 'w', encoding='utf-8', newline='').write(nl.join(out))
new = [l for i, l in enumerate(L, 1) if i not in drop]
s = nl.join(new)
s = s.replace('mod area;' + nl, 'mod approval;' + nl + 'mod area;' + nl + 'mod culprit;' + nl, 1)
s = s.replace('mod shell_shape;' + nl, 'mod shell_shape;' + nl + 'mod verify_client;' + nl, 1)
s = s.replace('pub use self::area::', 'pub use self::culprit::Culprit;' + nl + 'use self::approval::*;' + nl + 'use self::verify_client::*;' + nl + 'pub use self::area::', 1)
open(p, 'w', encoding='utf-8', newline='').write(s)
print('crlf', crlf)
