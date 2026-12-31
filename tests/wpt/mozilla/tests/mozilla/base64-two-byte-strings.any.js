// META: title=atob() and btoa() of slices of strings with a code unit above U+00FF

// SpiderMonkey keeps a slice from inside a two-byte part of a concatenation in two bytes per
// code unit, whatever code units the slice has. QuickJS narrows such a slice to one byte per code
// unit, so there these strings are Latin-1 strings.
function twoByte(string) {
  return ("\u0100" + string + "\u0100").slice(1, -1);
}

const latin1 = Array.from({ length: 256 }, (_, i) => String.fromCharCode(i)).join("");
const encoded = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==";

test(() => {
  assert_equals(btoa(twoByte(latin1)), encoded);
}, "btoa() of a slice with the code units 0 to 255");

test(() => {
  assert_equals(atob(twoByte(encoded)), latin1);
  assert_equals(atob(twoByte(" " + encoded.replace(/(.{76})/g, "$1\n"))), latin1);
}, "atob() of a slice of base64, with and without whitespace");

test(() => {
  // Neither its 63 code units nor its 64 bytes in UTF-8 fail on their number.
  const invalid = "A".repeat(62) + "\xC1";
  assert_throws_dom("InvalidCharacterError", () => atob(invalid));
  assert_throws_dom("InvalidCharacterError", () => atob(twoByte(invalid)));
}, "atob() of alphabet symbols and U+00C1, as it is and as a slice");

test(() => {
  // Each input would be valid if the surrogate were cut to its low byte.
  assert_throws_dom("InvalidCharacterError", () => btoa(latin1 + "\ud800"));
  assert_throws_dom("InvalidCharacterError", () => btoa(latin1 + "\udc41"));
  assert_throws_dom("InvalidCharacterError", () => atob("AAA\ud841"));
  assert_throws_dom("InvalidCharacterError", () => atob("AAA\udc41"));
}, "atob() and btoa() of a string with a lone high or low surrogate");
