import {createFileRoute} from '@tanstack/react-router';

import {BrowserSection} from '../components/settings/ConfigSections';

export const Route = createFileRoute('/settings/browser')({component: BrowserSection});
