// The marks, embeddings, overrides and isolates of the Unicode bidirectional algorithm.
const DIRECTION_CHANGES = /[؜‎‏‪-‮⁦-⁩]/g
const HEX = 16

/**
 * Returns `text` with the characters that change the direction of text escaped, as
 * `mirrord replay` prints them, because they would show the text in another order than the bytes
 * that a replay sends.
 */
export function visible(text: string): string {
  return text.replace(
    DIRECTION_CHANGES,
    (c) => `\\u{${c.codePointAt(0)?.toString(HEX)}}`,
  )
}
