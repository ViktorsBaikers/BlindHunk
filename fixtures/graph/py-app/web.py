from flask import Flask

app = Flask(__name__)


@app.route("/users/<int:user_id>")
def show_user(user_id: int) -> str:
    return str(user_id)
