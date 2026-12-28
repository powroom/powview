import { expect, test } from 'bun:test'
import { shellWord } from './shell'

/** The shell reads the word and prints it back: the value must come out unchanged. */
function echoed(word: string): string {
  const run = Bun.spawnSync(['sh', '-c', `printf '%s' ${word}`], { stdout: 'pipe', stderr: 'pipe' })
  expect(run.exitCode).toBe(0)
  return run.stdout.toString()
}

test('a plain database name is written without quotes', () => {
  expect(shellWord('shop_2026')).toBe('shop_2026')
})

test.each(['my shop', "it's", '$(touch /tmp/pwned)', 'a;b', 'x`id`', '', 'tab\tx', '*', 'a"b'])(
  'the shell reads %p back as one word',
  (name) => {
    expect(echoed(shellWord(name))).toBe(name)
  },
)

test('a name with a space is quoted, so it is one argument', () => {
  expect(shellWord('my shop')).toBe("'my shop'")
})
