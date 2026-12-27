import { execFileSync } from 'node:child_process'
import { copyFileSync, mkdirSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

// The site renders the current source OpenAPI contract alongside pinned
// published-release downloads. Keep the strict release check for explicit
// release verification, while allowing ordinary source docs builds.
process.env.ALLOW_UNRELEASED_API_CONTRACT ??= '1'
const { compatibility, downloadUrl, installers, packages, portable, prerelease, releaseUrl, tag } = await import('./release.mjs')

const generated = new URL('../public/generated/', import.meta.url)
mkdirSync(generated, { recursive: true })
copyFileSync(new URL('../../desktop/src-tauri/icons/32x32.png', import.meta.url), new URL('favicon.png', generated))

for (const [source, name] of [
  ['openapi.yaml', 'http-api'],
  ['platform-entitlements.openapi.yaml', 'platform-entitlements'],
]) {
  copyFileSync(new URL(`../${source}`, import.meta.url), new URL(source, generated))
  execFileSync('redocly', ['build-docs', source, '--inlineBundle', '--output',
    fileURLToPath(new URL(`${name}.html`, generated))], {
    env: { ...process.env, REDOCLY_TELEMETRY: 'off' },
    stdio: 'inherit',
  })
}

const targets = {
  'linux-deb-ubuntu-22.04': 'Ubuntu 22.04 x64',
  'linux-deb-ubuntu-24.04': 'Ubuntu 24.04 x64',
  'linux-rpm': 'RPM-based Linux x64',
  'linux-appimage': 'Linux x64 (AppImage)',
  'windows-nsis-x64': 'Windows x64',
  'windows-portable-x64': 'Windows x64 (portable ZIP)',
  'macos-dmg-arm64': 'macOS 13+ (Apple Silicon)',
  'macos-dmg-x64': 'macOS 13+ (Intel)',
}

const table = [
  '| Platform | Installer | SHA-256 |',
  '| --- | --- | --- |',
  ...installers.map(({ artifact, file, sha256 }) => {
    const target = targets[artifact.replace(/^desktop-release-/, '')]
    if (!target) throw new Error(`Missing installer platform label for ${artifact}`)
    return `| ${target} | [${file}](${downloadUrl(file)}) | \`${sha256}\` |`
  }),
  `| Linux x64 (portable tar.gz) | [${portable.name}](${downloadUrl(portable.name)}) | \`${portable.sha256}\` |`,
]
const asset = (file, label = file) => `[${label}](${downloadUrl(file)})`
writeFileSync(new URL('./release.generated.md', import.meta.url), [
  `These downloads are from ${prerelease ? 'the evaluation prerelease ' : ''}[${tag}](${releaseUrl}), built from [\`${compatibility.desktop.source_commit.slice(0, 7)}\`](https://github.com/BelOAI/proctoring/commit/${compatibility.desktop.source_commit}).`,
  '',
  ...table,
  '',
  '| Component | Version or download |',
  '| --- | --- |',
  `| Helm chart | \`${compatibility.chart.oci}:${compatibility.chart.version}\` · ${asset(`proctoring-${compatibility.chart.version}.tgz`, 'Chart archive')} |`,
  `| Server image | \`${compatibility.server.image}@${compatibility.server.digest}\` |`,
  ...packages.map(({ name, file }) => `| ${name} | ${asset(file)} |`),
  `| Desktop source toolkit | ${asset(compatibility.desktop.toolkit_artifact)} |`,
  `| Provisioning | ${asset('repack.md', 'Release guide')} · ${asset('installation.schema.json', 'Configuration schema')} · ${asset('CLIENT_BUILD.json', 'Linux portable manifest')} |`,
  `| Verification | ${asset('SHA256SUMS')} · ${asset('build-manifest.json', 'Build manifest')} · ${asset('compatibility.json', 'Compatibility manifest')} |`,
  '',
].join('\n'))

const [typescript, react, python] = packages.map(({ file }) => downloadUrl(file))
writeFileSync(new URL('./sdk-install.generated.md', import.meta.url),
  ['```sh', 'npm install \\', `  ${typescript} \\`, `  ${react}`, '```', ''].join('\n'))
writeFileSync(new URL('./python-install.generated.md', import.meta.url),
  ['```sh', 'python -m pip install \\', `  ${python}`, '```', ''].join('\n'))
