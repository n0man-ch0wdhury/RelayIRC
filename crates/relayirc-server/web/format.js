// Bold text, colours and spoilers: from what people type, such as **bold**, to
// the codes that IRC clients have in common, and from those to styles.
// The terminal client does the same in format.rs.

const CODES = { '\x02': 'bold', '\x1d': 'italic', '\x1f': 'underline', '\x1e': 'struck', '\x11': 'code', '\x16': 'reversed' };
const COLOUR = '\x03';
const HEX_COLOUR = '\x04';
const RESET = '\x0f';
/** A colour on itself cannot be read, which is how clients agree to write spoilers. */
const SPOILER = `${COLOUR}01,01`;

/** In the order of their numbers. */
export const COLOURS = ['white', 'black', 'navy', 'green', 'red', 'brown', 'purple', 'orange',
  'yellow', 'lime', 'teal', 'cyan', 'blue', 'pink', 'grey', 'silver'];

/** Longest first. What is in `code` stays as it is. */
const MARKS = [['**', '\x02', '\x02'], ['~~', '\x1e', '\x1e'], ['||', SPOILER, COLOUR], ['`', '\x11', '\x11'], ['*', '\x1d', '\x1d']];

/** Line breaks are to be seen. */
const UNSEEN = /(?!\n)[\p{Cc}\p{Bidi_Control}]/u;
const WORD = /[\p{L}\p{N}]/u;

function scan(text) {
  let plain = '';
  let style = {};
  const spans = [];
  for (let i = 0; i < text.length; i += 1) {
    const char = text[i];
    if (char === COLOUR) {
      const [digits] = /^\d{1,2}(?:,\d{1,2})?/.exec(text.slice(i + 1, i + 6)) ?? [''];
      const [front, back] = digits.split(',').map(Number);
      const { front: _, back: before, ...rest } = style;
      style = digits ? { ...rest, front, back: back ?? before } : rest;
      i += digits.length;
    } else if (char === HEX_COLOUR) {
      const [digits] = /^[\da-f]{6}(?:,[\da-f]{6})?/i.exec(text.slice(i + 1, i + 14)) ?? [''];
      i += digits.length;
    } else if (char === RESET) {
      style = {};
    } else if (Object.hasOwn(CODES, char)) {
      style = { ...style, [CODES[char]]: !style[CODES[char]] };
    } else if (!UNSEEN.test(char)) {
      const last = spans.at(-1);
      if (last?.style === style) last.to += 1;
      else if (Object.values(style).some((value) => value !== undefined && value !== false)) {
        spans.push({ from: plain.length, to: plain.length + 1, style });
      }
      plain += char;
    }
  }
  return { plain, spans, style };
}

/** Text without codes and characters that could disguise it, and the styles of its parts. */
export function read(text) {
  const { plain, spans } = scan(text);
  for (const span of spans) {
    const { front, back } = span.style;
    if (front !== undefined && front === back) span.style = { ...span.style, spoiler: true };
  }
  return { text: plain, spans };
}

/** The codes that are still in force at the end of a text, for a message that continues it. */
export function unfinished(text) {
  const { style } = scan(text);
  const codes = Object.entries(CODES).filter(([, name]) => style[name]).map(([code]) => code);
  const digits = [style.front, style.back].filter((n) => n !== undefined).map((n) => String(n).padStart(2, '0'));
  return codes.join('') + (digits.length ? COLOUR + digits.join(',') : '');
}

/** Where a mark that begins at `start` ends, or -1. */
function closing(text, mark, start) {
  const from = start + mark.length;
  if (WORD.test(text[start - 1] ?? ' ') || text[start - 1] === mark[0] || /\s/.test(text[from] ?? ' ')) return -1;
  if (mark === '*' && text[from] === '*') return -1;
  for (let at = text.indexOf(mark, from + 1); at >= 0; at = text.indexOf(mark, at + 1)) {
    // Of several, the last ones: ***both***.
    while (mark !== '`' && mark !== '*' && text[at + mark.length] === mark[0]) at += 1;
    const double = mark === '*' && (text[at - 1] === '*' || text[at + 1] === '*');
    if (!double && !/\s/.test(text[at - 1]) && !WORD.test(text[at + mark.length] ?? ' ')) return at;
  }
  return -1;
}

/** Turns marks into codes. Those that do not enclose anything stay as they are. */
export function write(text) {
  let coded = '';
  for (let i = 0; i < text.length;) {
    const address = /^https?:\/\/\S+/i.exec(text.slice(i));
    if (address) {
      coded += address[0];
      i += address[0].length;
      continue;
    }
    if (text[i] === '\\' && '*~|`'.includes(text[i + 1] ?? ' ')) {
      coded += text[i + 1];
      i += 2;
      continue;
    }
    const found = MARKS.filter(([mark]) => text.startsWith(mark, i))
      .map((mark) => [...mark, closing(text, mark[0], i)]).find(([, , , end]) => end >= 0);
    if (found) {
      const [mark, on, off, end] = found;
      const inner = text.slice(i + mark.length, end);
      coded += on + (mark === '`' ? inner : write(inner)) + off;
      i = end + mark.length;
    } else {
      coded += text[i];
      i += 1;
    }
  }
  return coded;
}

export function coloured(name, text) {
  const number = COLOURS.indexOf(name.toLowerCase());
  if (number < 0) throw new Error(`Colours are ${COLOURS.join(', ')}`);
  // A comma would be taken for that of a background.
  const apart = text.startsWith(',') ? '\x02\x02' : '';
  return `${COLOUR}${String(number).padStart(2, '0')}${apart}${write(text)}`;
}

/** Cuts a text at the edges of its spans: pairs of a piece and its style. */
export function pieces({ text, spans }) {
  const all = [];
  let end = 0;
  for (const { from, to, style } of spans) {
    if (from > end) all.push([text.slice(end, from), {}]);
    all.push([text.slice(from, to), style]);
    end = to;
  }
  if (end < text.length) all.push([text.slice(end), {}]);
  return all;
}

/** What may be shown, in one line, where people have not asked for spoilers. */
export const veiled = (line) => pieces(line).map(([text, style]) => (style.spoiler ? '▒▒▒' : text)).join('').replaceAll('\n', ' ');

/** What someone may have typed to get this, as far as that can be said. */
export function marked(line) {
  const names = [['code', '`'], ['italic', '*'], ['struck', '~~'], ['bold', '**'], ['spoiler', '||']];
  const typed = pieces(line).map(([text, style]) => {
    const inner = text.trim();
    if (!inner) return text;
    const marks = names.filter(([name]) => style[name]).map(([, mark]) => mark);
    return text.replace(inner, () => marks.reduce((all, mark) => mark + all + mark, inner));
  }).join('');
  return read(write(typed)).text === line.text ? typed : line.text;
}
