import {createFileRoute} from '@tanstack/react-router';

import {GeneralSection} from '../components/settings/ConfigSections';

export const Route = createFileRoute('/settings/general')({component: GeneralSection});
