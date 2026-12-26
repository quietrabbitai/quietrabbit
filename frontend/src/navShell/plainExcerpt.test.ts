// items.id=1098: node --experimental-strip-types src/navShell/plainExcerpt.test.ts
import assert from 'node:assert/strict'
import { plainExcerpt } from './plainExcerpt.ts'

const same = (text: string) => assert.equal(plainExcerpt(text), text)
const to = (text: string, shown: string) => assert.equal(plainExcerpt(text), shown)

// Bold and italic.
to('Try **rye flour** first.', 'Try rye flour first.')
to('__Very important__ and *quite* _so_.', 'Very important and quite so.')
to('***both***', 'both')
to('(**Note**: dry)', '(Note: dry)')
// A mark whose partner was cut off.
to('…rye flour** first', '…rye flour first')
to('then add **rye fl…', 'then add rye fl…')
// Headings. Lines arrive joined, so one can stand in the middle.
to('## Feeding Feed it daily.', 'Feeding Feed it daily.')
to('…wet. ### Next steps', '…wet. Next steps')
to('# Title', 'Title')
to('Done. # Next', 'Done. Next')
// Lists.
to('- first', 'first')
to('* first', 'first')
to('+ first', 'first')
to('…- first', '…first')
to('Steps: - stir. - wait.', 'Steps: stir. wait.')
to('flour * **Rye:** dark', 'flour Rye: dark')
// Code.
to('Run `git log` now', 'Run git log now')
to('```python print(1) ``` done', 'print(1) done')
to('```sh ls', 'ls')
to('``` ls ```', 'ls')
to('the `git lo…', 'the git lo…')
// Inside code nothing is a mark.
to('call `__init__` and `a ** b` with `*args`', 'call __init__ and a ** b with *args')
to('``` x = **kwargs ```', 'x = **kwargs')

// Not marks.
same('2 * 3 = 6 and 4 * 5 = 20')
same('2 ** 10 or 2**10')
same('snake_case and __init__ and a_b_c')
same('*.txt and *.md')
same('def f(*args, **kwargs):')
same('C# is fine, item # 3, ticket #12')
same('well - maybe, 5 - 2')
same('5 * 3 and x*y*z')
same('a lone ` mark in a whole message')
same('<b>not markup</b> [link](x)')
to('', '')
console.log('plainExcerpt.test.ts: ok')
