import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs'
import { join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import { load } from 'cheerio'

const dist = fileURLToPath(new URL('./dist/', import.meta.url))
const site = new URL('https://beloai.github.io/proctoring/')
const pages = readdirSync(dist, { recursive: true }).filter((file) =>
  file.endsWith('.html') && !file.startsWith('generated/'),
)
const ids = new Map()
const failures = new Set()

function loadPage(file) {
  const page = load(readFileSync(file, 'utf8'))
  ids.set(file, new Set(page('[id]').map((_, node) => node.attribs.id).get()))
  return page
}

for (const file of pages) {
  const page = loadPage(join(dist, file))
  for (const node of page('a[href], img[src], script[src], link[rel="stylesheet"][href], link[rel="icon"][href]').get()) {
    const raw = node.attribs.href ?? node.attribs.src
    const location = new URL(raw, new URL(file, site))
    if (location.origin !== site.origin) continue
    if (!location.pathname.startsWith(site.pathname)) {
      failures.add(`${file}: ${raw} is outside ${site.pathname}`)
      continue
    }
    let target = join(dist, decodeURIComponent(location.pathname.slice(site.pathname.length)))
    if (existsSync(target) && statSync(target).isDirectory()) target = join(target, 'index.html')
    if (!existsSync(target)) {
      failures.add(`${file}: ${raw} is missing`)
      continue
    }
    if (location.hash && target.endsWith('.html')) {
      if (!ids.has(target)) loadPage(target)
      if (!ids.get(target).has(decodeURIComponent(location.hash.slice(1)))) {
        failures.add(`${file}: ${relative(dist, target)}${location.hash} has no matching anchor`)
      }
    }
  }
}

if (failures.size) {
  console.error([...failures].join('\n'))
  process.exitCode = 1
} else {
  console.log(`Checked site links in ${pages.length} HTML pages`)
}
