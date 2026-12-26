/*@note
  Template of the decoy page script. The sign-in form always answers "wrong login or password"
  after a pause and posts an empty JSON body: nothing typed is read into the request, stored or
  logged. The renderer drops this note before the file is served.
@*/
(function () {
  "use strict";

  var {{j_loader_ms}} = [{{loader_ms}}];
  var {{j_answer_ms}} = [{{answer_ms}}];

  var {{j_boot}} = document.getElementById("{{i_boot}}");
  var {{j_app}} = document.getElementById("{{i_app}}");
  var {{j_form}} = document.getElementById("{{i_form}}");
  var {{j_msg}} = document.getElementById("{{i_msg}}");
  var {{j_submit}} = document.getElementById("{{i_submit}}");
  var {{j_user}} = document.getElementById("{{i_user}}");
  var {{j_pass}} = document.getElementById("{{i_pass}}");

  function {{j_pause}}({{j_range}}) {
    return {{j_range}}[0] + Math.random() * ({{j_range}}[1] - {{j_range}}[0]);
  }

  function {{j_show}}({{j_text}}, {{j_info}}) {
    {{j_msg}}.textContent = {{j_text}};
    {{j_msg}}.className = {{j_info}} ? "{{c_msg}} {{c_info}}" : "{{c_msg}}";
    {{j_msg}}.hidden = false;
  }

  fetch("{{health_path}}", { cache: "no-store" })
    .catch(function () { return null; })
    .then(function () {
      setTimeout(function () {
        {{j_boot}}.hidden = true;
        {{j_app}}.hidden = false;
        {{j_user}}.focus();
      }, {{j_pause}}({{j_loader_ms}}));
    });

  {{j_form}}.addEventListener("submit", function ({{j_event}}) {
    {{j_event}}.preventDefault();
    {{j_msg}}.hidden = true;
    if (!{{j_user}}.value.trim() || !{{j_pass}}.value) {
      {{j_show}}("{{t_empty}}");
      return;
    }
    {{j_submit}}.disabled = true;
    var {{j_started}} = Date.now();
    fetch("{{session_path}}", { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" })
      .catch(function () { return null; })
      .then(function ({{j_answer}}) {
        var {{j_wait}} = Math.max(0, {{j_pause}}({{j_answer_ms}}) - (Date.now() - {{j_started}}));
        setTimeout(function () {
          {{j_submit}}.disabled = false;
          {{j_pass}}.value = "";
          if ({{j_answer}} && {{j_answer}}.status === 429) {
            {{j_show}}("{{t_often}}");
          } else if ({{j_answer}}) {
            {{j_show}}("{{t_wrong}}");
          } else {
            {{j_show}}("{{t_down}}");
          }
          {{j_pass}}.focus();
        }, {{j_wait}});
      });
  });

  document.getElementById("{{i_forgot}}").addEventListener("click", function ({{j_event}}) {
    {{j_event}}.preventDefault();
    {{j_show}}("{{forgot_text}}", true);
  });
})();
