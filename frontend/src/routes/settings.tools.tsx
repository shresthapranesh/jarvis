import {createFileRoute} from '@tanstack/react-router';

import {ToolsSection} from '../components/settings/ConfigSections';

export const Route = createFileRoute('/settings/tools')({component: ToolsSection});
