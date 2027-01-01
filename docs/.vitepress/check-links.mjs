import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs'
import { join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parse } from 'parse5'

const dist = fileURLToPath(new URL('./dist/', import.meta.url))
const site = new URL('https://beloai.github.io/proctoring/')
const pages = readdirSync(dist, { recursive: true }).filter((file) =>
  file.endsWith('.html') && !file.startsWith('generated/'),
)
const ids = new Map()
const failures = new Set()

function loadPage(file) {
  const anchors = new Set()
  const links = []
  const visit = node => {
    const attrs = new Map(node.attrs?.map(({ name, value }) => [name, value]))
    if (attrs.has('id')) anchors.add(attrs.get('id'))
    if (node.tagName === 'a' || (node.tagName === 'link' &&
        /(?:^|\s)(?:stylesheet|icon)(?:\s|$)/i.test(attrs.get('rel')))) {
      if (attrs.has('href')) links.push(attrs.get('href'))
    } else if (['img', 'script'].includes(node.tagName) && attrs.has('src')) {
      links.push(attrs.get('src'))
    }
    node.childNodes?.forEach(visit)
    if (node.content) visit(node.content)
  }
  visit(parse(readFileSync(file, 'utf8')))
  ids.set(file, anchors)
  return links
}

for (const file of pages) {
  for (const raw of loadPage(join(dist, file))) {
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
