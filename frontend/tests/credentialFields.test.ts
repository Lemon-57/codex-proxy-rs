import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
// eslint-disable-next-line test/no-import-node-test
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { credentialFieldCandidates } from '../src/views/fleet-reauth/utils/credentialFields.ts'

interface SplitCase {
  name: string
  fields: string[]
  candidates: string[][]
}

const here = dirname(fileURLToPath(import.meta.url))
const vectors = JSON.parse(
  readFileSync(resolve(here, '../../backend/crates/fleet/kit/fixtures/credential-split-vectors.json'), 'utf8'),
) as { cases: SplitCase[] }

test('credential candidates match shared synthetic vectors and round-trip joined fields', () => {
  assert.ok(vectors.cases.length > 0)
  for (const item of vectors.cases) {
    const candidates = credentialFieldCandidates(item.fields.join('----'))
    assert.deepEqual(candidates, item.candidates, item.name)
    assert.ok(
      candidates.some(candidate => JSON.stringify(candidate) === JSON.stringify(item.fields)),
      `${item.name} round-trip`,
    )
  }
})
