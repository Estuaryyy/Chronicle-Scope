import { createRoot } from 'react-dom/client';
import { App } from './App';
import './styles.css';

createRoot(document.getElementById('root')!).render(<App />);

// Ctrl + wheel resizes the grid text (see Grid); the page itself never zooms.
window.addEventListener('wheel', (e) => e.ctrlKey && e.preventDefault(), { passive: false });
