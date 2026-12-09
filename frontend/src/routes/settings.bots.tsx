import {createFileRoute} from '@tanstack/react-router';

import {BotsSection} from '../components/settings/ConfigSections';

export const Route = createFileRoute('/settings/bots')({component: BotsSection});
