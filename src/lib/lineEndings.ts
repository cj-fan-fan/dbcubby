// A text area turns every \r\n and lone \r into \n. Values written by Windows programs
// mostly use \r\n, so editing one word would quietly change every line ending. Editors keep
// the real text in their state, show the text area `shown(text)`, and take its edits back
// through `keepLineEndings`: lines that are still there keep their own ending, new lines get
// the ending the text uses most.

const EOL = /\r\n|\r|\n/g;

/** The text as a text area shows it. */
export function shown(text: string): string {
  return text.includes("\r") ? text.replace(EOL, "\n") : text;
}

interface Line {
  text: string;
  eol: string; // "" for the last line
}

function lines(text: string): Line[] {
  const out: Line[] = [];
  let at = 0;
  for (const m of text.matchAll(EOL)) {
    out.push({ text: text.slice(at, m.index), eol: m[0] });
    at = m.index + m[0].length;
  }
  out.push({ text: text.slice(at), eol: "" });
  return out;
}

/** `edited` (from a text area, \n only) with the line endings of `before` put back. */
export function keepLineEndings(before: string, edited: string): string {
  if (!before.includes("\r")) return edited;
  const old = lines(before);
  const now = edited.split("\n");
  const count = new Map<string, number>();
  for (const l of old) if (l.eol) count.set(l.eol, (count.get(l.eol) ?? 0) + 1);
  let usual = "\n";
  for (const [eol, n] of count) if (n > (count.get(usual) ?? 0)) usual = eol;
  // Lines unchanged at the start and at the end are the same lines as before.
  let head = 0;
  while (head < now.length && head < old.length && now[head] === old[head].text) head++;
  let tail = 0;
  while (
    tail < now.length - head &&
    tail < old.length - head &&
    now[now.length - 1 - tail] === old[old.length - 1 - tail].text
  )
    tail++;
  let out = "";
  for (let i = 0; i < now.length; i++) {
    out += now[i];
    if (i === now.length - 1) break;
    // The ending after line i: that of the same line before, if it is one and had one.
    // Lines changed in place (as many lines as before) are the same lines too.
    const same =
      i < head || now.length === old.length
        ? old[i]
        : i >= now.length - tail
          ? old[old.length - (now.length - i)]
          : undefined;
    out += same?.eol || usual;
  }
  return out;
}
