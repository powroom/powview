/**
 * The shortest password the server accepts, counted in characters. Same as MIN_PASSWORD_LENGTH
 * in crates/powview-core/src/auth/password.rs, which checks it again when a password is set.
 */
export const MIN_PASSWORD_LENGTH = 8

/** Whether a password is shorter than the minimum. Counts code points, as the server does, so an emoji is one character. */
export function isShortPassword(password: string): boolean {
  return [...password].length < MIN_PASSWORD_LENGTH
}
