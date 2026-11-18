import { defineConfig } from 'vitepress'

const siteTitle = 'rtpbridge'
const siteDescription = 'RTP media routing server in Rust'
const siteUrl = 'https://zyno-io.github.io/rtpbridge/'
const ogImage = `${siteUrl}og-image.png`

// Working notes kept out of search engines; still published and linkable.
const noindexPaths = [/^plans\//, /^incident-research\//, /^security-performance-remediation-/]

export default defineConfig({
  title: siteTitle,
  description: siteDescription,
  base: '/rtpbridge/',
  head: [
    ['meta', { property: 'og:type', content: 'website' }],
    ['meta', { property: 'og:site_name', content: siteTitle }],
    ['meta', { property: 'og:image', content: ogImage }],
    ['meta', { property: 'og:image:width', content: '1200' }],
    ['meta', { property: 'og:image:height', content: '630' }],
    ['meta', { property: 'og:image:alt', content: `${siteTitle} — ${siteDescription}` }],
    ['meta', { name: 'twitter:card', content: 'summary_large_image' }],
    ['meta', { name: 'twitter:image', content: ogImage }]
  ],
  transformPageData(pageData) {
    const title = !pageData.title
      ? siteTitle
      : pageData.frontmatter.titleTemplate === false
        ? pageData.title
        : `${pageData.title} | ${siteTitle}`
    const description = pageData.description || siteDescription
    const path = pageData.relativePath
      .replace(/(^|\/)index\.md$/, '$1')
      .replace(/\.md$/, '.html')
    const url = siteUrl + path
    pageData.frontmatter.head ??= []
    pageData.frontmatter.head.push(
      ['meta', { property: 'og:title', content: title }],
      ['meta', { property: 'og:description', content: description }],
      ['meta', { property: 'og:url', content: url }],
      ['meta', { name: 'twitter:title', content: title }],
      ['meta', { name: 'twitter:description', content: description }],
      ['link', { rel: 'canonical', href: url }]
    )
    if (noindexPaths.some((re) => re.test(pageData.relativePath))) {
      pageData.frontmatter.head.push(['meta', { name: 'robots', content: 'noindex' }])
    }
  },
  themeConfig: {
    nav: [
      { text: 'Guide', link: '/guide/getting-started' },
      { text: 'Protocol', link: '/protocol/overview' },
      { text: 'Reference', link: '/reference/codecs' },
      { text: 'GitHub', link: 'https://github.com/zyno-io/rtpbridge' }
    ],
    sidebar: [
      {
        text: 'Guide',
        items: [
          { text: 'Getting Started', link: '/guide/getting-started' },
          { text: 'Architecture', link: '/guide/architecture' },
          { text: 'Configuration', link: '/guide/configuration' },
          { text: 'Deployment', link: '/guide/deployment' },
          { text: 'Troubleshooting', link: '/guide/troubleshooting' },
          { text: 'Observability', link: '/guide/observability' },
          { text: 'Performance Tuning', link: '/guide/performance' },
          { text: 'Disaster Recovery', link: '/guide/disaster-recovery' }
        ]
      },
      {
        text: 'Control Protocol',
        items: [
          { text: 'Overview', link: '/protocol/overview' },
          { text: 'Sessions', link: '/protocol/session' },
          { text: 'Server', link: '/protocol/server' },
          { text: 'Endpoints', link: '/protocol/endpoints' },
          { text: 'WebSocket Audio', link: '/protocol/websocket' },
          { text: 'File Playback', link: '/protocol/file-playback' },
          { text: 'DTMF', link: '/protocol/dtmf' },
          { text: 'Recording', link: '/protocol/recording' },
          { text: 'VAD', link: '/protocol/vad' },
          { text: 'Fax Tone Detection', link: '/protocol/fax' },
          { text: 'Statistics', link: '/protocol/stats' },
          { text: 'Events', link: '/protocol/events' }
        ]
      },
      {
        text: 'Reference',
        items: [
          { text: 'Codecs', link: '/reference/codecs' },
          { text: 'SRTP', link: '/reference/srtp' }
        ]
      },
      {
        text: 'Incident Research',
        items: [
          {
            text: 'WebRTC Receive-Task Wedge',
            link: '/incident-research/webrtc-recv-task-wedge'
          },
          {
            text: 'WebRTC RTP-Mode Pending Packet Loss',
            link: '/incident-research/webrtc-rtp-mode-pending-packet-loss'
          }
        ]
      }
    ],
    socialLinks: [
      { icon: 'github', link: 'https://github.com/zyno-io/rtpbridge' }
    ]
  }
})
