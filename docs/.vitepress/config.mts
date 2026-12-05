import { existsSync, statSync } from 'node:fs'
import { dirname, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig } from 'vitepress'

const docs = fileURLToPath(new URL('../', import.meta.url))
const repo = resolve(docs, '..')
const github = 'https://github.com/BelOAI/proctoring'
const base = '/proctoring/'

export default defineConfig({
  title: 'Proctoring Toolkit',
  description: 'Deploy, integrate, record, and review supervised sessions.',
  lang: 'en',
  base,
  lastUpdated: true,
  head: [['link', { rel: 'icon', type: 'image/png', href: `${base}generated/favicon.png` }]],
  sitemap: { hostname: 'https://beloai.github.io/proctoring/' },
  markdown: {
    config(md) {
      const renderLink = md.renderer.rules.link_open ??
        ((tokens, index, options, _, renderer) => renderer.renderToken(tokens, index, options))
      md.renderer.rules.link_open = (tokens, index, options, env, renderer) => {
        const link = tokens[index].attrGet('href')
        if (link && !/^(?:[a-z]+:|[\/#])/i.test(link) && env.path) {
          const [path, fragment] = link.split('#', 2)
          const target = resolve(dirname(env.path), decodeURI(path))
          const sourcePath = relative(repo, target).split(sep).join('/')
          if (!sourcePath.startsWith('../') && existsSync(target)) {
            if (sourcePath === 'docs/openapi.yaml' || sourcePath === 'docs/platform-entitlements.openapi.yaml') {
              tokens[index].attrSet('href', `/generated/${target.split(sep).at(-1)}`)
            } else if (!sourcePath.startsWith('docs/') || !path.endsWith('.md')) {
              const kind = statSync(target).isDirectory() ? 'tree' : 'blob'
              tokens[index].attrSet('href', `${github}/${kind}/main/${sourcePath}${fragment ? '#' + fragment : ''}`)
            }
          }
        }
        return renderLink(tokens, index, options, env, renderer)
      }
    },
  },
  themeConfig: {
    nav: [
      { text: 'Home', link: '/' },
      { text: 'Docs', link: '/start' },
      { text: 'Examples', link: '/examples/' },
    ],
    search: { provider: 'local' },
    socialLinks: [{ icon: 'github', link: github }],
    editLink: { pattern: `${github}/edit/main/docs/:path` },
    sidebar: [
      { text: 'Get started', items: [
        { text: 'Choose a path', link: '/start' },
        { text: 'Examples', link: '/examples/' },
        { text: 'Downloads and compatibility', link: '/releases' },
      ] },
      { text: 'Deploy and operate', items: [
        { text: 'Kubernetes deployment', link: '/deploying' },
        { text: 'Operations and recovery', link: '/operations' },
        { text: 'Architecture', link: '/architecture' },
      ] },
      { text: 'Integrate', items: [
        { text: 'Connect a host platform', link: '/platform-integration' },
        { text: 'Runnable host example', link: '/integration-example' },
        { text: 'OIDC claims', link: '/oidc-claims' },
        { text: 'Entitlement builder', link: '/entitlement-builder' },
        { text: 'API and SDKs', link: '/reference' },
        { text: 'Live viewing', link: '/live-view-leases' },
      ] },
      { text: 'Record and review', items: [
        { text: 'Desktop guide', link: '/desktop' },
        { text: 'Reviewer guide', link: '/review' },
        { text: 'Evidence integrity', link: '/evidence-integrity' },
        { text: 'Media validation', link: '/media-validation' },
        { text: 'Analysis results', link: '/analysis-results' },
      ] },
      { text: 'Qualification and publishing', collapsed: true, items: [
        { text: 'Qualification matrix', link: '/qualification' },
        { text: 'fMP4 capture qualification', link: '/qualification/fmp4-capture' },
        { text: 'Model provenance', link: '/model-provenance' },
        { text: 'Maintain the docs', link: '/maintaining-docs' },
        { text: 'Release workflow', link: '/releasing' },
      ] },
    ],
  },
})
