import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import catppuccin from '@catppuccin/starlight';
import starlightLinksValidator from 'starlight-links-validator';

export default defineConfig({
  site: 'https://docs.thurm.rs',
  trailingSlash: 'always',
  integrations: [
    starlight({
      title: 'Thurm',
      description: 'A native macOS terminal with persistent sessions, coding agent controls, remote workspaces, and a browser cockpit.',
      logo: { src: './src/assets/icon.png', alt: '' },
      favicon: '/favicon.png',
      social: [
        { icon: 'external', label: 'thurm.rs', href: 'https://thurm.rs/' },
        { icon: 'github', label: 'GitHub', href: 'https://github.com/nklmilojevic/thurm' },
      ],
      components: {
        ThemeProvider: './src/components/ThemeProvider.astro',
        ThemeSelect: './src/components/ThemeSelect.astro',
      },
      editLink: {
        baseUrl: 'https://github.com/nklmilojevic/thurm/edit/main/docs/',
      },
      lastUpdated: true,
      customCss: [
        '@fontsource-variable/jetbrains-mono',
        './src/styles/custom.css',
      ],
      expressiveCode: {
        themes: ['catppuccin-mocha'],
        styleOverrides: {
          borderRadius: '0.75rem',
          borderColor: '#3a3b4f',
          codeBackground: '#1e1e2e',
          codeFontFamily: "'TX-02', 'JetBrains Mono Variable', ui-monospace, monospace",
          codeFontSize: '0.9rem',
          uiFontFamily: "'Allo', ui-sans-serif, system-ui, sans-serif",
          frames: {
            editorBackground: '#1e1e2e',
            terminalBackground: '#1e1e2e',
            editorTabBarBackground: '#1e1e2e',
            editorActiveTabBackground: '#1e1e2e',
            editorActiveTabIndicatorTopColor: 'transparent',
            editorTabBarBorderBottomColor: '#3a3b4f',
            terminalTitlebarBackground: '#1e1e2e',
            terminalTitlebarBorderBottomColor: '#3a3b4f',
            frameBoxShadowCssValue: 'none',
          },
        },
      },
      sidebar: [
        {
          label: 'Get started',
          items: [
            { label: 'Overview', slug: 'index' },
            'install',
            'usage',
          ],
        },
        {
          label: 'Configure',
          items: ['configuration', 'configuration-reference'],
        },
        {
          label: 'Guides',
          items: ['cli', 'agents', 'agent-prompts', 'agent-integration', 'sessions', 'remote', 'iroh-relay', 'linux-server', 'attach', 'neovim', 'workflows', 'plugins'],
        },
        {
          label: 'Help',
          items: ['troubleshooting', 'development'],
        },
      ],
      plugins: [
        catppuccin({
          dark: { flavor: 'mocha', accent: 'blue' },
          light: { flavor: 'latte', accent: 'blue' },
        }),
        starlightLinksValidator(),
      ],
    }),
  ],
});
