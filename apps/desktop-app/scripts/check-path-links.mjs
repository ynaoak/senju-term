/* Self-test for the terminal's filesystem-path matcher (`findPathsInLine` in
 * ui/app.js).
 *
 * The matcher decides which characters of every output line become a clickable
 * link, so a regex that is slightly too greedy underlines punctuation, and one
 * slightly too shy drops the last character of a filename — both invisible in
 * a screenshot and both annoying every single day. The cases below are the
 * shapes real build/test output actually produces.
 *
 * app.js is a plain script, not a module (the LP-and-app rule: no bundler), so
 * the functions are lifted out by the marker comments that bracket them and
 * evaluated here. If those markers move, this fails loudly rather than
 * silently testing nothing.
 *
 *   node scripts/check-path-links.mjs
 */
import fs from 'fs';
import path from 'path';
import { fileURLToPath } from 'url';

const here = path.dirname(fileURLToPath(import.meta.url));
const appJs = fs.readFileSync(path.join(here, '..', 'ui', 'app.js'), 'utf8');

const BEGIN = 'const PATH_PATTERNS';
const END = '/** Menu rows for one path';
const from = appJs.indexOf(BEGIN);
const to = appJs.indexOf(END);
if (from < 0 || to < 0 || to <= from) {
  console.error(
    `check-path-links: could not lift the matcher out of ui/app.js.\n` +
      `  Looked for ${JSON.stringify(BEGIN)} .. ${JSON.stringify(END)}.\n` +
      `  If that code moved or was renamed, update these markers — do not delete the check.`
  );
  process.exit(1);
}
const { findPathsInLine, pathExtensionCandidates, logicalLineAt, hitToRange } = new Function(
  `${appJs.slice(from, to)}; return { findPathsInLine, pathExtensionCandidates, logicalLineAt, hitToRange };`
)();

// `pathFromSelection` decides what the right-click menu acts on, and it sits
// below the lifted span, so it is pulled out on its own.
const SEL_BEGIN = 'function pathFromSelection(term) {';
const selFrom = appJs.indexOf(SEL_BEGIN);
const selTo = selFrom < 0 ? -1 : appJs.indexOf('\n}\n', selFrom);
if (selFrom < 0 || selTo < 0) {
  console.error(
    `check-path-links: could not lift ${JSON.stringify(SEL_BEGIN)} out of ui/app.js.\n` +
      `  If that function moved or was renamed, update this marker — do not delete the check.`
  );
  process.exit(1);
}
const pathFromSelection = new Function(
  `${appJs.slice(from, to)}\n${appJs.slice(selFrom, selTo + 2)}; return pathFromSelection;`
)();

const CASES = [
  // Plain absolute paths.
  ['/usr/local/bin/senju', ['/usr/local/bin/senju']],
  ['"quoted /var/log/app.log" here', ['/var/log/app.log']],
  ['a=/opt/tool/bin b=/opt/tool/etc', ['/opt/tool/bin', '/opt/tool/etc']],
  // Sentence punctuation is not part of the filename.
  ['error: cannot open /etc/hosts.', ['/etc/hosts']],
  ['wrote (/usr/lib/libfoo.so).', ['/usr/lib/libfoo.so']],
  // rustc/grep locations: the line:col belongs to the message, not the file.
  ['  --> /home/user/senju-term/src/lib.rs:42:13', ['/home/user/senju-term/src/lib.rs']],
  // `~` is expanded by the backend, which is the side that knows the home dir.
  ['see ~/work/notes.md for details', ['~/work/notes.md']],
  // Windows drive-absolute and UNC.
  ['C:\\Users\\naoaki\\Documents\\report.docx', ['C:\\Users\\naoaki\\Documents\\report.docx']],
  ['copied to \\\\nas\\share\\backup', ['\\\\nas\\share\\backup']],
  // A URL's path must stay one link (WebLinksAddon's), never two.
  ['open https://example.com/a/b/c now', []],
  ['git clone https://github.com/o/r.git /tmp/r', ['/tmp/r']],
  // Relative paths are deliberately not linked: without cwd tracking they
  // would resolve against the wrong directory.
  ['relative src/lib.rs is not linked', []],
  ['./configure --prefix=/usr/local', ['/usr/local']],
  // Quoted paths may hold spaces; the hit is the contents, not the quotes.
  ['cd "C:\\Program Files\\App" now', ['C:\\Program Files\\App']],
  ["open '/Users/me/My Docs/f.txt' ok", ['/Users/me/My Docs/f.txt']],
  ['cat "/Users/me/My Docs/f.txt:12:3"', ['/Users/me/My Docs/f.txt']],
  // Shell-escaped spaces in POSIX paths are one hit, unescaped in `text`.
  ['/home/me/My\\ Docs/a.txt', ['/home/me/My Docs/a.txt']],
  ['ls /home/me/My\\ Docs/a.txt b', ['/home/me/My Docs/a.txt']],
  // Unquoted plain spaces: the sync matcher alone stops at the space (the disk
  // check in extendPathHits does the rest).
  ['PS C:\\Users\\Foo Bar>', ['C:\\Users\\Foo']],
  // Nothing worth linking.
  ['bare / and ~ are skipped', []],
  ['no paths here at all', []],
];

let failed = 0;
for (const [line, want] of CASES) {
  const got = findPathsInLine(line).map((h) => h.text);
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    failed++;
    console.error(`  FAIL ${JSON.stringify(line)}\n       got  ${JSON.stringify(got)}\n       want ${JSON.stringify(want)}`);
  }
}

// The reported offsets are what xterm underlines and hit-tests, so they have
// to slice back to exactly the matched path — a match with the right text but
// the wrong columns puts the link on the neighbouring words.
for (const [line] of CASES) {
  for (const hit of findPathsInLine(line)) {
    // `text` may differ from the raw slice only by `\ ` -> ` ` in POSIX paths.
    const raw = line.slice(hit.start, hit.end);
    const slice = /^[~/]/.test(raw) ? raw.replace(/\\ /g, ' ') : raw;
    if (slice !== hit.text) {
      failed++;
      console.error(
        `  FAIL offsets in ${JSON.stringify(line)}\n       [${hit.start},${hit.end}) slices to ${JSON.stringify(slice)}, not ${JSON.stringify(hit.text)}`
      );
    }
  }
}

// The right-click menu resolves the path under the pointer by testing the
// clicked column against these same offsets (pathAtPoint in ui/app.js). Getting
// the boundaries wrong there means right-clicking the punctuation *next to* a
// path silently offers to reveal it.
const COLUMN_CASES = [
  // [line, column, expected path]
  ['error in /home/user/app/src/main.rs:42 while building', 9, '/home/user/app/src/main.rs'],
  ['error in /home/user/app/src/main.rs:42 while building', 34, '/home/user/app/src/main.rs'],
  ['error in /home/user/app/src/main.rs:42 while building', 8, ''],   // the space before
  ['error in /home/user/app/src/main.rs:42 while building', 35, ''],  // the ':' after
  ['error in /home/user/app/src/main.rs:42 while building', 0, ''],
  ['no paths on this line at all', 4, ''],
];
for (const [line, col, want] of COLUMN_CASES) {
  const hit = findPathsInLine(line).find((h) => col >= h.start && col < h.end);
  const got = hit ? hit.text : '';
  if (got !== want) {
    failed++;
    console.error(
      `  FAIL column ${col} of ${JSON.stringify(line)}\n       got  ${JSON.stringify(got)}\n       want ${JSON.stringify(want)}`
    );
  }
}

// The PowerShell-prompt case: the candidates are what the backend is asked to
// stat, so they must include the full directory and carry the right end column.
{
  const line = 'PS C:\\Users\\Foo Bar> ';
  const [hit] = findPathsInLine(line);
  const cands = pathExtensionCandidates(line, hit);
  const want = { text: 'C:\\Users\\Foo Bar', end: 'PS C:\\Users\\Foo Bar'.length };
  if (!cands.some((c) => c.text === want.text && c.end === want.end)) {
    failed++;
    console.error(`  FAIL candidates for ${JSON.stringify(line)}\n       got  ${JSON.stringify(cands)}\n       want ${JSON.stringify(want)}`);
  }
  const posix = '/Users/me/My Docs/x';
  const [ph] = findPathsInLine(posix);
  const pc = pathExtensionCandidates(posix, ph);
  if (!pc.some((c) => c.text === '/Users/me/My Docs/x' && c.end === posix.length)) {
    failed++;
    console.error(`  FAIL candidates for ${JSON.stringify(posix)}: ${JSON.stringify(pc)}`);
  }
  const none = 'ls /tmp/a  b';
  if (pathExtensionCandidates(none, findPathsInLine(none)[0]).length) {
    failed++;
    console.error('  FAIL double space must not extend');
  }
}

// A selection only counts when it is entirely one path: acting on a path found
// inside a selected sentence would reveal something never pointed at.
const SELECTION_CASES = [
  ['/home/user/x.txt', '/home/user/x.txt'],
  ['  /home/user/x.txt \n', '/home/user/x.txt'],
  ['~/notes.md', '~/notes.md'],
  ['C:\\Users\\me\\a.txt', 'C:\\Users\\me\\a.txt'],
  ['see /home/user/x.txt now', ''],
  ['just words', ''],
  ['', ''],
  // No whitespace, so these reach the "is the selection *exactly* one path"
  // test rather than being rejected before it.
  ['(/tmp/a.txt)', ''],
  // Spaces: allowed for a single line that starts like an absolute path.
  ['C:\\Users\\Foo Bar\\a.txt', 'C:\\Users\\Foo Bar\\a.txt'],
  ['"/Users/me/My Docs"', '/Users/me/My Docs'],
  ['/Users/me/My\\ Docs', '/Users/me/My Docs'],
  ['/Users/me/My Docs\n/tmp/x', ''],
  ['/Users/me/My Docs.', ''],
  ['x/home/user/a.txt', ''],
];
for (const [selection, want] of SELECTION_CASES) {
  const got = pathFromSelection({ getSelection: () => selection });
  if (got !== want) {
    failed++;
    console.error(
      `  FAIL selection ${JSON.stringify(selection)}\n       got  ${JSON.stringify(got)}\n       want ${JSON.stringify(want)}`
    );
  }
}

// Soft-wrapped rows: xterm marks a continuation row `isWrapped`, and a path that
// hit the right edge must be scanned as one logical line (logicalLineAt), with
// ranges mapped back to (row, column) cells (hitToRange). The fake buffer is
// built from row strings: a '\u0000' stands for an empty cell, and a char in
// `wide` is double-width (followed by a width-0 cell, as xterm lays it out).
function fakeBuffer(rows, cols, wrapped = [], wide = '') {
  const lines = rows.map((str, r) => {
    const cells = [];
    for (const ch of str) {
      const w = wide.includes(ch) ? 2 : 1;
      cells.push({ getChars: () => (ch === '\u0000' ? '' : ch), getWidth: () => w });
      if (w === 2) cells.push({ getChars: () => '', getWidth: () => 0 });
    }
    while (cells.length < cols) cells.push({ getChars: () => '', getWidth: () => 1 });
    return { isWrapped: wrapped.includes(r), length: cols, getCell: (x) => cells[x] };
  });
  return { getLine: (i) => lines[i] };
}
{
  const check = (name, ok, detail) => {
    if (!ok) {
      failed++;
      console.error(`  FAIL wrap: ${name}${detail ? `\n       ${detail}` : ''}`);
    }
  };
  const full = '/home/user/very/long/path/file.txt';
  const c2 = 12;
  const b2 = fakeBuffer([full.slice(0, c2), full.slice(c2, 2 * c2), full.slice(2 * c2)], c2, [1, 2]);
  const l0 = logicalLineAt(b2, 0);
  check('joined text from row 0', l0.text === full, JSON.stringify(l0.text));
  const l2 = logicalLineAt(b2, 2);
  check('joined text from last row', l2.text === full, JSON.stringify(l2.text));
  const l1 = logicalLineAt(b2, 1);
  check('joined text from middle row', l1.text === full, JSON.stringify(l1.text));
  const hits = findPathsInLine(l0.text);
  check('single hit', hits.length === 1 && hits[0].text === full, JSON.stringify(hits));
  const rng = hitToRange(l0.cells, hits[0].start, hits[0].end);
  check(
    'range spans rows',
    rng.start.x === 1 && rng.start.y === 1 && rng.end.y === 3 && rng.end.x === full.length - 2 * c2,
    JSON.stringify(rng)
  );

  // Two-row case: the path begins on row 0 after a prefix.
  const b3 = fakeBuffer(['x /home/user/very/long/pa', 'th/file.txt'], 25, [1]);
  const j3 = logicalLineAt(b3, 1);
  check('two-row join', j3.text === 'x /home/user/very/long/path/file.txt', JSON.stringify(j3.text));
  const h3 = findPathsInLine(j3.text)[0];
  const r3 = hitToRange(j3.cells, h3.start, h3.end);
  check('two-row range', r3.start.x === 3 && r3.start.y === 1 && r3.end.y === 2 && r3.end.x === 11, JSON.stringify(r3));

  // A path with a space wrapped exactly at the space: the ' ' is a real cell
  // filling the last column, so it must survive the join.
  const sp = fakeBuffer(['/Users/me/My ', 'Docs/a.txt'], 13, [1]);
  const js = logicalLineAt(sp, 0);
  check('space at wrap kept', js.text === '/Users/me/My Docs/a.txt', JSON.stringify(js.text));
  const hs = findPathsInLine(js.text)[0];
  const cs = pathExtensionCandidates(js.text, hs);
  check(
    'spaced candidate',
    cs.some((c) => c.text === '/Users/me/My Docs/a.txt' && c.end === js.text.length),
    JSON.stringify(cs)
  );

  // A row that is not a continuation is a different line.
  const nw = fakeBuffer(['/tmp/a', '/tmp/b'], 10, []);
  check('unwrapped row not joined', logicalLineAt(nw, 0).text === '/tmp/a' && logicalLineAt(nw, 1).text === '/tmp/b');
  const nw2 = fakeBuffer(['/tmp/aaaa', 'bbb', 'ccc'], 9, [1]);
  check('stops at next unwrapped row', logicalLineAt(nw2, 0).text === '/tmp/aaaabbb' && logicalLineAt(nw2, 2).text === 'ccc');

  // Wide characters: columns come from cells, and the blank cell xterm leaves
  // at the end of a row (the wide char did not fit) is dropped at the wrap.
  const wd = fakeBuffer(['あ /tmp/ab\u0000', 'cd/e.txt'], 10, [1], 'あ');
  const jw = logicalLineAt(wd, 0);
  check('wide join', jw.text === 'あ /tmp/abcd/e.txt', JSON.stringify(jw.text));
  const hw = findPathsInLine(jw.text)[0];
  check('wide hit start column', jw.cells[hw.start].x === 3 && jw.cells[hw.start].y === 0, JSON.stringify(jw.cells[hw.start]));
  const rw = hitToRange(jw.cells, hw.start, hw.end);
  check('wide range', rw.start.x === 4 && rw.start.y === 1 && rw.end.y === 2 && rw.end.x === 8, JSON.stringify(rw));
  const wideCell = jw.cells[0];
  check('wide cell width', wideCell.x === 0 && wideCell.w === 2);

  // maxRows caps the walk but always includes the queried row.
  const many = fakeBuffer(Array.from({ length: 10 }, (_, i) => String(i)), 1, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
  const capped = logicalLineAt(many, 5, 4);
  check('maxRows cap', capped.text.length === 4 && capped.cells.some((c) => c.y === 5), JSON.stringify(capped.text));
  const cappedTop = logicalLineAt(many, 0, 4);
  check('maxRows cap at top', cappedTop.text === '0123', JSON.stringify(cappedTop.text));
  const cappedEnd = logicalLineAt(many, 9, 4);
  check('maxRows cap at bottom', cappedEnd.text === '6789', JSON.stringify(cappedEnd.text));
}

if (failed) {
  console.error(`path-links self-test: ${failed} FAILED`);
  process.exit(1);
}
console.log(
  `path-links self-test: OK (${CASES.length} lines, ${COLUMN_CASES.length} columns, ${SELECTION_CASES.length} selections)`
);
