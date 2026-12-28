/**
 * Text of an existing object, or a comment, as the forms send it. Text the person did not change
 * is sent exactly as it is, spaces included, so opening a form plans no change. Changed text is
 * trimmed, as every typed name is.
 */

/**
 * The text to send for `current`, the saved text, when the person typed `typed`. An unchanged text is
 * `current` itself. A changed text is trimmed. Applying it again to its own result gives the same text.
 */
export function editedText(current: string, typed: string): string {
  return typed === current ? current : typed.trim()
}
