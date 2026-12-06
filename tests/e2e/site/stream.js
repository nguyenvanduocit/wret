// A WebSocket that answers what the page sends, and a server-sent event stream.
const shown = (id) => {
  const seen = [];
  return (e) => {
    seen.push(e.data);
    document.getElementById(id).textContent = seen.join(' | ');
  };
};

const ws = new WebSocket('ws://' + location.host + '/ws');
ws.onopen = () => ws.send('ping');
ws.onmessage = shown('ws');

const events = new EventSource('/events');
const showEvent = shown('sse');
events.onmessage = showEvent;
events.addEventListener('update', showEvent);
