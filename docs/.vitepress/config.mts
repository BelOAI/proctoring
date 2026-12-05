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
      { text: 'Docs', link: '/operate/deploy-with-helm' },
      { text: 'Examples', link: '/start/first-session' },
    ],
    notFound: {
      title: 'Guide not found',
      quote: 'Open the documentation home to find the current guides.',
      linkLabel: 'Open the documentation home',
      linkText: 'Documentation home',
    },
    search: { provider: 'local' },
    socialLinks: [{ icon: 'github', link: github }],
    editLink: { pattern: `${github}/edit/main/docs/:path` },
    sidebar: [
      { text: 'Get started', items: [
        { text: 'Run your first session', link: '/start/first-session' },
        { text: 'Downloads and compatibility', link: '/reference/downloads' },
      ] },
      { text: 'Deploy and operate', items: [
        { text: 'Deploy with Helm', link: '/operate/deploy-with-helm' },
        { text: 'Operate and recover', link: '/operate/operate-and-recover' },
        { text: 'Set up the analysis worker', link: '/operate/set-up-analysis-worker' },
        { text: 'Set up the entitlement service', link: '/operate/set-up-entitlement-service' },
      ] },
      { text: 'Integrate a platform', items: [
        { text: 'Connect your identity provider', link: '/integrate/connect-identity-provider' },
        { text: 'Launch the desktop app', link: '/integrate/launch-desktop' },
        { text: 'Synchronize session changes', link: '/integrate/sync-session-changes' },
        { text: 'Embed evidence review', link: '/integrate/embed-review' },
        { text: 'Enable live viewing', link: '/integrate/enable-live-viewing' },
      ] },
      { text: 'Record and review', items: [
        { text: 'Install the desktop app', link: '/record/install-desktop' },
        { text: 'Build a desktop installer', link: '/record/build-desktop' },
        { text: 'Record and submit a session', link: '/record/record-and-submit' },
        { text: 'Review a recording', link: '/record/review-recording' },
      ] },
      { text: 'Reference', items: [
        { text: 'API and SDKs', link: '/reference/api' },
        { text: 'Configuration', link: '/reference/configuration' },
        { text: 'Claims and scopes', link: '/reference/claims-and-scopes' },
        { text: 'Evidence and media formats', link: '/reference/evidence-and-media' },
        { text: 'Analysis capabilities', link: '/reference/analysis-capabilities' },
        { text: 'Release verification', link: '/reference/verification' },
      ] },
      { text: 'Contribute', collapsed: true, items: [
        { text: 'Publish the documentation', link: '/contribute/publish-documentation' },
      ] },
    ],
  },
})
