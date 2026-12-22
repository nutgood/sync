// The version prefix is part of the restore string, never a challenge answer.
export function numberedGroups(key: string) {
  return key.split("-").map((value, index) => ({ number: index + 1, value }));
}

export function recoveryFile(key: string): string {
  return [
    key,
    "",
    "Keep this file private. To recover your account, paste the first line or the entire file.",
    "",
    "Verification groups",
    ...numberedGroups(key).map(({ number, value }) => "Group " + String(number).padEnd(2) + "  " + value),
    "",
  ].join("\n");
}

// Allow the whole download to be pasted. Keep the original parser's support
// for bare keys, whitespace, case variants and multiple lines of raw symbols.
export function restoreText(input: string): string {
  const first = input.trimStart().split(/\r?\n/, 1)[0].trim();
  if (/^FSMK1(?:-[A-Z0-9]{4}){15}$/i.test(first) && /\r?\nVerification groups\r?\n/.test(input))
    return first;
  return input;
}
