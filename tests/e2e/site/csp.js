// Its source map lives on another origin, which the page's CSP (connect-src 'self') blocks.
document.getElementById('csp').textContent = 'csp script ran';
