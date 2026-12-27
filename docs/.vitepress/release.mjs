import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'

const repo = 'BelOAI/proctoring'
const releaseDir = new URL('./release/', import.meta.url)
const read = (file) => readFileSync(new URL(file, releaseDir))
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex')

export const compatibility = JSON.parse(read('compatibility.json'))
export const installers = JSON.parse(read('desktop-installers.json'))
const workstation = JSON.parse(read('CLIENT_BUILD.json'))
export const portable = workstation.files[0]
export const tag = `v${compatibility.version}`
export const prerelease = compatibility.qualification_scope === 'virtualized-ci-only'
export const releaseUrl = `https://github.com/${repo}/releases/tag/${tag}`
export const downloadUrl = (file) => `https://github.com/${repo}/releases/download/${tag}/${file}`
export const checksums = Object.fromEntries(
  read('SHA256SUMS').toString().trim().split('\n').map((line) => {
    const [, hash, file] = /^([0-9a-f]{64})\s+\.\/(.+)$/.exec(line)
    return [file, hash]
  }),
)
export const packages = [
  { name: 'TypeScript SDK', file: `beloai-proctoring-sdk-${compatibility.version}.tgz` },
  { name: 'React Review', file: `beloai-proctoring-review-${compatibility.version}.tgz` },
  { name: 'Python SDK', file: `beloai_proctoring_sdk-${compatibility.version}-py3-none-any.whl` },
]

assert.match(tag, /^v\d+\.\d+\.\d+$/)
assert.deepEqual(installers, compatibility.desktop.installers)
assert.equal(workstation.sourceCommit, compatibility.desktop.source_commit)
assert.equal(workstation.sourceTag, tag)
assert.equal(workstation.version, compatibility.version)
assert.equal(workstation.files.length, 1)
assert.equal(portable.name, `beloai-proctoring-${compatibility.version}-linux-x64.tar.gz`)
assert.equal(checksums[portable.name], portable.sha256)
assert.equal(installers.length, 8)
assert.equal(new Set(installers.map(i => i.artifact)).size, installers.length)
for (const { file, sha256: expected, source_sha } of installers) {
  assert.equal(checksums[file], expected, file)
  assert.equal(source_sha, compatibility.desktop.source_commit, file)
}
for (const file of ['desktop-installers.json', 'compatibility.json', 'CLIENT_BUILD.json']) {
  assert.equal(sha256(read(file)), checksums[file], file)
}
for (const input of compatibility.desktop.repack.inputs) {
  assert.equal(input.source_sha, workstation.sourceCommit)
  assert.equal(checksums[input.file], input.sha256)
}
for (const file of ['repack.md', 'installation.schema.json', 'repack.py']) assert.ok(checksums[file], file)
for (const { file } of packages) assert.ok(checksums[file], file)
assert.equal(checksums[compatibility.desktop.toolkit_artifact], compatibility.desktop.toolkit_sha256)
const sourceOpenapiHash = sha256(readFileSync(new URL('../openapi.yaml', import.meta.url)))
if (sourceOpenapiHash !== checksums['openapi.yaml']) {
  assert.equal(
    process.env.ALLOW_UNRELEASED_API_CONTRACT,
    '1',
    'Set ALLOW_UNRELEASED_API_CONTRACT=1 only when building docs for an unreleased source contract',
  )
}

if (process.argv.includes('--remote')) {
  const manifest = JSON.parse(execFileSync('gh', [
    'api', `repos/${repo}/releases/tags/${tag}`,
  ], { encoding: 'utf8' }))
  assert.equal(manifest.tag_name, tag)
  assert.equal(manifest.draft, false)
  assert.equal(manifest.prerelease, prerelease)
  const assets = new Map(manifest.assets.map((asset) => [asset.name, asset]))
  assert.equal(assets.get('SHA256SUMS')?.digest, `sha256:${sha256(read('SHA256SUMS'))}`)
  for (const [file, checksum] of Object.entries(checksums)) {
    assert.equal(assets.get(file)?.digest, `sha256:${checksum}`, file)
  }
}
