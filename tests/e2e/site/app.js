// Browser storage: the page reads state a previous visit left behind.
const visit = document.getElementById('visit');
visit.textContent = localStorage.getItem('seen') ? 'Welcome back' : 'First visit';
document.getElementById('mark').onclick = () => {
  localStorage.setItem('seen', '1');
  visit.textContent = 'Welcome back';
};

// HTTP Range: two different byte ranges of the same file.
const range = (r) => fetch('/data.txt', { headers: { Range: r } }).then((x) => x.text());
range('bytes=0-4').then((t) => { document.getElementById('r1').textContent = t; });
document.getElementById('more').onclick = async () => {
  document.getElementById('r2').textContent = await range('bytes=6-10');
};

// Long-poll request that never finishes while the page is open.
fetch('/poll').catch(() => {});

// Cross-site iframe (127.0.0.1 vs localhost are different sites).
document.getElementById('frame').src =
  'http://localhost:' + (Number(location.port) + 1) + '/frame.html';

// Content that loads only when scrolled into view.
new IntersectionObserver(async (entries, obs) => {
  if (!entries[0].isIntersecting) return;
  obs.disconnect();
  const j = await (await fetch('/more.json')).json();
  document.getElementById('lazy').textContent = 'Lazy section: ' + j.text;
}).observe(document.getElementById('lazy'));

//# sourceMappingURL=app.js.map
